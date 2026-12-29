#![allow(clippy::type_complexity)]

use anyhow::{Context, Result, anyhow, ensure};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tree_sitter::{Node, Parser, Point};

/// Parses a unified diff and returns a map of filename -> list of modified line ranges.
/// Line numbers are 0-based to align with Tree-sitter's Point API.
pub fn parse_diff_ranges(diff: &str) -> HashMap<String, Vec<(usize, usize)>> {
    let mut files: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut current_file: Option<String> = None;
    let mut hunk_old_rem: usize = 0;
    let mut hunk_new_rem: usize = 0;

    let chunk_header_re = Regex::new(r"@@ -\d+(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap();
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            current_file = None;
            hunk_old_rem = 0;
            hunk_new_rem = 0;
            continue;
        }
        if hunk_old_rem > 0 || hunk_new_rem > 0 {
            if let Some(first) = line.as_bytes().first() {
                match first {
                    b'+' => {
                        hunk_new_rem = hunk_new_rem.saturating_sub(1);
                        continue;
                    }
                    b'-' => {
                        hunk_old_rem = hunk_old_rem.saturating_sub(1);
                        continue;
                    }
                    b' ' => {
                        hunk_old_rem = hunk_old_rem.saturating_sub(1);
                        hunk_new_rem = hunk_new_rem.saturating_sub(1);
                        continue;
                    }
                    b'\\' => continue,
                    _ => {
                        hunk_old_rem = 0;
                        hunk_new_rem = 0;
                    }
                }
            } else {
                hunk_old_rem = hunk_old_rem.saturating_sub(1);
                hunk_new_rem = hunk_new_rem.saturating_sub(1);
                continue;
            }
        }
        if let Some(raw_fname) = line.strip_prefix("+++ b/") {
            // Strip git trailing tab (paths containing spaces) or unified-diff timestamps.
            let fname = raw_fname
                .split('\t')
                .next()
                .unwrap_or(raw_fname)
                .to_string();
            current_file = Some(fname);
        } else if line.starts_with("+++ ") {
            // Deleted files have no post-image and must not inherit another file's hunks.
            current_file = None;
        } else if line.starts_with("@@")
            && let Some(fname) = &current_file
            && let Some(caps) = chunk_header_re.captures(line)
        {
            let old_count: usize = caps
                .get(1)
                .map(|m| m.as_str().parse().unwrap_or(1))
                .unwrap_or(1);
            let start: usize = caps
                .get(2)
                .map(|m| m.as_str().parse().unwrap_or(1))
                .unwrap_or(1);
            let count: usize = caps
                .get(3)
                .map(|m| m.as_str().parse().unwrap_or(1))
                .unwrap_or(1);
            hunk_old_rem = old_count;
            hunk_new_rem = count;
            if count > 0 {
                // Convert to 0-based indices for tree-sitter
                let start_0 = start.saturating_sub(1);
                let end_0 = start_0.saturating_add(count.saturating_sub(1));
                files
                    .entry(fname.clone())
                    .or_default()
                    .push((start_0, end_0));
            }
        }
    }

    // Merge overlapping/adjacent ranges (within 10 lines)
    for ranges in files.values_mut() {
        ranges.sort_by_key(|r| r.0);
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for r in ranges.iter() {
            if let Some(last) = merged.last_mut() {
                if r.0 <= last.1.saturating_add(10) {
                    last.1 = std::cmp::max(last.1, r.1);
                } else {
                    merged.push(*r);
                }
            } else {
                merged.push(*r);
            }
        }
        *ranges = merged;
    }

    files
}

const MAX_PREFETCH_CHARS: usize = 200_000;
const BINARY_SNIFF_BYTES: usize = 8192;

type LineRangeMap = BTreeMap<PathBuf, BTreeSet<(usize, usize)>>;

fn add_range(map: &mut LineRangeMap, path: PathBuf, start: usize, end: usize) {
    map.entry(path).or_default().insert((start, end));
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_SNIFF_BYTES).any(|&b| b == 0)
}

/// Immutable Git revision with blob and parsed C AST caches scoped to this repository and commit.
struct SourceSnapshot<'a> {
    repository: &'a Path,
    sha: String,
    blobs: HashMap<PathBuf, Arc<str>>,
    binary_paths: HashSet<PathBuf>,
    trees: HashMap<PathBuf, Option<Arc<tree_sitter::Tree>>>,
}

const SPAWN_BLOCKING_PARSE_BYTES: usize = 64 * 1024;
const MAX_PREFETCH_BLOB_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LS_TREE_STDOUT_BYTES: usize = 64 * 1024;

fn parse_c_tree(source_code: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_c::LANGUAGE.into()).ok()?;
    parser.parse(source_code, None)
}

impl<'a> SourceSnapshot<'a> {
    async fn new(repository: &'a Path, target_sha: &str) -> Result<Self> {
        ensure!(
            matches!(target_sha.len(), 40 | 64)
                && target_sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "Prefetch requires a full target commit SHA"
        );
        let output = crate::git_cmd::in_dir_async(repository)
            .args([
                "-c",
                "safe.bareRepository=all",
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{target_sha}^{{commit}}"),
            ])
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "Cannot resolve prefetch commit {target_sha}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(Self {
            repository,
            sha: String::from_utf8_lossy(&output.stdout).trim().to_string(),
            blobs: HashMap::new(),
            binary_paths: HashSet::new(),
            trees: HashMap::new(),
        })
    }

    fn is_binary(&self, path: &Path) -> bool {
        self.binary_paths.contains(path)
    }

    async fn read(&mut self, path: &Path) -> Result<Arc<str>> {
        if let Some(content) = self.blobs.get(path) {
            return Ok(content.clone());
        }
        let path_str = path.to_string_lossy();
        if !is_valid_prefetch_path(path_str.as_ref()) {
            self.binary_paths.insert(path.to_path_buf());
            let empty: Arc<str> = Arc::from("");
            self.blobs.insert(path.to_path_buf(), empty.clone());
            return Ok(empty);
        }
        let mut meta_cmd = crate::git_cmd::in_dir_async(self.repository);
        meta_cmd.args([
            "-c",
            "safe.bareRepository=all",
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "-l",
            &self.sha,
            "--",
            path_str.as_ref(),
        ]);
        let meta = crate::toolbox::command::capped_output_with_limit(
            &mut meta_cmd,
            MAX_LS_TREE_STDOUT_BYTES,
        )
        .await
        .with_context(|| format!("Failed to inspect prefetch entry {}:{}", self.sha, path_str))?;
        ensure!(
            meta.is_usable(),
            "Cannot inspect prefetch entry {}:{}: {}",
            self.sha,
            path_str,
            String::from_utf8_lossy(&meta.stderr).trim()
        );
        if meta.stdout_capped {
            self.binary_paths.insert(path.to_path_buf());
            let empty: Arc<str> = Arc::from("");
            self.blobs.insert(path.to_path_buf(), empty.clone());
            return Ok(empty);
        }
        let expected_path = path_str.as_bytes();
        let header = meta
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .find_map(|entry| {
                let tab = entry.iter().position(|&b| b == b'\t')?;
                let (hdr, entry_path) = entry.split_at(tab);
                if &entry_path[1..] == expected_path {
                    Some(String::from_utf8_lossy(hdr))
                } else {
                    None
                }
            })
            .ok_or_else(|| anyhow!("Cannot read prefetch blob {}:{}", self.sha, path_str))?;
        let mut fields = header.split_whitespace();
        let mode = fields.next().unwrap_or("");
        let obj_type = fields.next().unwrap_or("");
        let oid = fields.next().unwrap_or("");
        let size_str = fields.next().unwrap_or("");

        // Skip non-blob entries (e.g. gitlink submodules mode 160000), symlinks,
        // and oversized blobs cleanly before reading their bytes into memory.
        let is_oversized = size_str
            .parse::<u64>()
            .map(|sz| sz > MAX_PREFETCH_BLOB_BYTES)
            .unwrap_or(true);
        if obj_type != "blob" || mode == "120000" || oid.is_empty() || is_oversized {
            self.binary_paths.insert(path.to_path_buf());
            let empty: Arc<str> = Arc::from("");
            self.blobs.insert(path.to_path_buf(), empty.clone());
            return Ok(empty);
        }

        let mut blob_cmd = crate::git_cmd::in_dir_async(self.repository);
        blob_cmd.args([
            "-c",
            "safe.bareRepository=all",
            "cat-file",
            "blob",
            "--end-of-options",
            oid,
        ]);
        let output = crate::toolbox::command::capped_output_with_limit(
            &mut blob_cmd,
            (MAX_PREFETCH_BLOB_BYTES as usize) + 1,
        )
        .await
        .with_context(|| format!("Failed to read prefetch blob {}:{}", self.sha, path_str))?;
        ensure!(
            output.is_usable(),
            "Cannot read prefetch blob {}:{}: {}",
            self.sha,
            path_str,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let content: Arc<str> = if output.stdout_capped
            || (output.stdout.len() as u64) > MAX_PREFETCH_BLOB_BYTES
            || is_binary_bytes(&output.stdout)
        {
            self.binary_paths.insert(path.to_path_buf());
            Arc::from("")
        } else {
            match String::from_utf8(output.stdout) {
                Ok(s) => s.into(),
                Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned().into(),
            }
        };
        self.blobs.insert(path.to_path_buf(), content.clone());
        Ok(content)
    }

    async fn read_with_c_tree(
        &mut self,
        path: &Path,
    ) -> Result<(Arc<str>, Option<Arc<tree_sitter::Tree>>)> {
        let content = self.read(path).await?;
        if let Some(cached) = self.trees.get(path) {
            return Ok((content, cached.clone()));
        }
        let path_str = path.to_string_lossy();
        let parsed = if self.is_binary(path) || !is_c_parseable_file(&path_str) {
            None
        } else if content.len() >= SPAWN_BLOCKING_PARSE_BYTES {
            let src = content.clone();
            tokio::task::spawn_blocking(move || parse_c_tree(&src).map(Arc::new))
                .await
                .context("tree-sitter parse task panicked")?
        } else {
            parse_c_tree(&content).map(Arc::new)
        };
        self.trees.insert(path.to_path_buf(), parsed.clone());
        Ok((content, parsed))
    }
}

/// Gather target-commit source without depending on the physical checkout.
pub async fn prefetch_context(repository: &Path, target_sha: &str, diff: &str) -> Result<String> {
    let mut snapshot = SourceSnapshot::new(repository, target_sha).await?;
    let file_ranges = parse_diff_ranges(diff);
    let mut range_map: LineRangeMap = BTreeMap::new();
    let mut symbols_to_lookup = HashSet::new();
    let mut already_extracted = HashSet::new();
    let mut called_functions = HashSet::new();

    // Phase 1: modified code — find enclosing blocks, types, and called functions.
    let mut caller_dirs: HashSet<&str> = HashSet::new();
    let mut modified_files: Vec<(&String, &Vec<(usize, usize)>)> = file_ranges.iter().collect();
    modified_files.sort_by_key(|(f, _)| *f);
    for (file, ranges) in modified_files {
        if ranges.is_empty() || !is_prefetchable_modified_file(file) {
            continue;
        }
        let file_path = PathBuf::from(file);
        let (content, tree) = snapshot.read_with_c_tree(&file_path).await?;
        if snapshot.is_binary(&file_path) {
            continue;
        }
        let tree_ref = tree.as_deref();
        if tree_ref.is_some()
            && let Some((dir, _)) = file.rsplit_once('/')
        {
            caller_dirs.insert(dir);
        }
        for &(start, end) in ranges {
            let defs = tree_ref
                .map(|t| overlapping_definitions_in_tree(t, start, end))
                .unwrap_or_default();
            if defs.is_empty() && !file.ends_with(".c") {
                let total_lines = content.lines().count();
                if total_lines > 0 {
                    let blk_start = start.saturating_sub(50);
                    let blk_end =
                        std::cmp::min(end.saturating_add(50), total_lines.saturating_sub(1));
                    add_range(&mut range_map, file_path.clone(), blk_start, blk_end);
                }
            } else {
                for (blk_start, blk_end) in defs {
                    add_range(&mut range_map, file_path.clone(), blk_start, blk_end);
                }
            }
            if let Some(t) = tree_ref {
                // Only record non-noisy definitions as already extracted so userspace test
                // stubs/mocks (e.g. tools/testing/vma/) cannot suppress canonical kernel or
                // compiler definitions needed by co-modified core files.
                if !is_noisy_tree(file) {
                    already_extracted
                        .extend(extract_defined_names_in_tree(t, &content, start, end));
                }
                symbols_to_lookup.extend(extract_type_names_in_tree(t, &content, start, end));
            }
        }
        if let Some(t) = tree_ref {
            called_functions.extend(extract_called_functions_in_tree(t, &content, ranges));
        }
    }

    // Remove symbols whose definitions are already in context.
    for sym in &already_extracted {
        symbols_to_lookup.remove(sym);
    }

    // Drop opaque container types.
    let opaque = find_opaque_types(&symbols_to_lookup, &file_ranges, &snapshot);
    for sym in &opaque {
        symbols_to_lookup.remove(sym);
    }

    // Merge called functions *after* opaque filtering — find_opaque_types looks
    // for `struct X *var` declarations, so non-struct names (function calls) would
    // all be falsely classified as opaque and dropped.
    called_functions.retain(|f| !already_extracted.contains(f));
    symbols_to_lookup.extend(called_functions);

    // _ops structs are large vtables (e.g. net_device_ops) — not useful for review.
    symbols_to_lookup.retain(|s| !s.ends_with("_ops"));

    let mut symbols: Vec<String> = symbols_to_lookup.into_iter().collect();
    symbols.sort();
    symbols.truncate(50);

    // Phase 2: look up referenced symbol definitions via git grep + tree-sitter.
    let resolved =
        resolve_symbol_definitions(repository, &mut snapshot, &symbols, &caller_dirs, None).await?;
    for (_, (path, start, end)) in resolved {
        add_range(&mut range_map, path, start, end);
    }

    render_range_map_with_budget(&range_map, &mut snapshot, &file_ranges, MAX_PREFETCH_CHARS).await
}

/// Prefetches external struct, enum, macro, and helper definitions referenced within
/// `start_line_1based..=end_line_1based` (1-based inclusive) of `file_path` at `target_sha`,
/// excluding definitions already located inside `file_path`.
pub async fn prefetch_external_definitions(
    repository: &Path,
    target_sha: &str,
    file_path: &str,
    start_line_1based: usize,
    end_line_1based: usize,
    max_chars: usize,
) -> Result<String> {
    let mut blocks = prefetch_external_definitions_for_chunks(
        repository,
        target_sha,
        file_path,
        &[(start_line_1based, end_line_1based)],
        max_chars,
    )
    .await?;
    Ok(blocks.pop().unwrap_or_default())
}

/// Prefetches external struct, enum, macro, and helper definitions for multiple
/// 1-based inclusive `(start_line, end_line)` chunks of `file_path` at `target_sha`,
/// sharing a single [`SourceSnapshot`] and batching `git grep` across all chunks.
pub async fn prefetch_external_definitions_for_chunks(
    repository: &Path,
    target_sha: &str,
    file_path: &str,
    chunk_ranges_1based: &[(usize, usize)],
    max_chars_per_chunk: usize,
) -> Result<Vec<String>> {
    if chunk_ranges_1based.is_empty() {
        return Ok(Vec::new());
    }
    if !file_path.ends_with(".c") && !file_path.ends_with(".h") {
        return Ok(vec![String::new(); chunk_ranges_1based.len()]);
    }

    let mut snapshot = SourceSnapshot::new(repository, target_sha).await?;
    let path_buf = PathBuf::from(file_path);
    let (content, file_tree) = snapshot.read_with_c_tree(&path_buf).await?;
    let total_lines = content.lines().count();
    if total_lines == 0 {
        return Ok(vec![String::new(); chunk_ranges_1based.len()]);
    }

    let already_extracted = file_tree
        .as_deref()
        .map(|t| extract_defined_names_in_tree(t, &content, 0, total_lines.saturating_sub(1)))
        .unwrap_or_default();
    let local_struct_member_types = file_tree
        .as_deref()
        .map(|t| extract_file_struct_member_types_in_tree(t, &content))
        .unwrap_or_default();
    let mut per_chunk_symbols: Vec<Vec<String>> = Vec::with_capacity(chunk_ranges_1based.len());
    let mut per_chunk_ranges: Vec<HashMap<String, Vec<(usize, usize)>>> =
        Vec::with_capacity(chunk_ranges_1based.len());
    let mut union_symbols: BTreeSet<String> = BTreeSet::new();

    for &(start_1, end_1) in chunk_ranges_1based {
        let start_0 = start_1.saturating_sub(1);
        let end_0 = end_1.saturating_sub(1).min(total_lines.saturating_sub(1));

        let mut file_ranges = HashMap::new();
        file_ranges.insert(file_path.to_string(), vec![(start_0, end_0)]);

        let mut symbols_to_lookup = file_tree
            .as_deref()
            .map(|t| extract_type_names_in_tree(t, &content, start_0, end_0))
            .unwrap_or_default();
        let mut called_functions = file_tree
            .as_deref()
            .map(|t| extract_called_functions_in_tree(t, &content, &[(start_0, end_0)]))
            .unwrap_or_default();

        // Expand file-local struct/union containers to their external member field types
        // before stripping intra-file names (`already_extracted`). Exempt expanded member
        // types from `find_opaque_types` because chained expressions (`ctx->member.field`)
        // do not bind a standalone variable of the member type.
        let mut expanded_members = HashSet::new();
        for sym in &symbols_to_lookup {
            if let Some(members) = local_struct_member_types.get(sym) {
                expanded_members.extend(members.iter().cloned());
            }
        }
        symbols_to_lookup.extend(expanded_members.iter().cloned());

        for sym in &already_extracted {
            symbols_to_lookup.remove(sym);
        }

        let opaque = find_opaque_types(&symbols_to_lookup, &file_ranges, &snapshot);
        for sym in &opaque {
            if !expanded_members.contains(sym) {
                symbols_to_lookup.remove(sym);
            }
        }

        called_functions.retain(|f| !already_extracted.contains(f));
        symbols_to_lookup.extend(called_functions);
        symbols_to_lookup.retain(|s| !s.ends_with("_ops"));

        let mut chunk_syms: Vec<String> = symbols_to_lookup.into_iter().collect();
        chunk_syms.sort();
        chunk_syms.truncate(55);
        for sym in &chunk_syms {
            union_symbols.insert(sym.clone());
        }
        per_chunk_symbols.push(chunk_syms);
        per_chunk_ranges.push(file_ranges);
    }

    let mut caller_dirs = HashSet::new();
    if let Some((dir, _)) = file_path.rsplit_once('/') {
        caller_dirs.insert(dir);
    }
    let scoped_pathspecs = build_chunk_prefetch_pathspecs(file_path);
    let scoped_refs: Vec<&str> = scoped_pathspecs.iter().map(String::as_str).collect();
    let all_symbols: Vec<String> = union_symbols.into_iter().collect();
    let mut resolved = resolve_symbol_definitions_with_pathspecs(
        repository,
        &mut snapshot,
        &all_symbols,
        &caller_dirs,
        Some(&path_buf),
        &scoped_refs,
        80,
    )
    .await?;

    // 2nd-hop nested struct/enum type resolution for embedded member structs inside Hop-1 headers.
    let mut hop1_to_hop2: HashMap<String, Vec<String>> = HashMap::new();
    let mut hop2_union: BTreeSet<String> = BTreeSet::new();
    for (sym, (def_path, start, end)) in &resolved {
        if !def_path.to_string_lossy().ends_with(".h") {
            continue;
        }
        if let Ok((def_content, def_tree)) = snapshot.read_with_c_tree(def_path).await {
            let mut nested = def_tree
                .as_deref()
                .map(|t| extract_type_names_in_tree(t, &def_content, *start, *end))
                .unwrap_or_default();
            nested.retain(|n| {
                !already_extracted.contains(n) && !resolved.contains_key(n) && !n.ends_with("_ops")
            });
            if !nested.is_empty() {
                let mut list: Vec<String> = nested.into_iter().collect();
                list.sort();
                list.truncate(6);
                for n in &list {
                    hop2_union.insert(n.clone());
                }
                hop1_to_hop2.insert(sym.clone(), list);
            }
        }
    }
    if !hop2_union.is_empty() {
        let hop2_vec: Vec<String> = hop2_union.into_iter().take(24).collect();
        let header_only_specs: Vec<&str> = scoped_refs
            .iter()
            .copied()
            .filter(|s| *s == "*.h" || s.ends_with('/'))
            .collect();
        if let Ok(hop2_resolved) = resolve_symbol_definitions_with_pathspecs(
            repository,
            &mut snapshot,
            &hop2_vec,
            &caller_dirs,
            Some(&path_buf),
            if header_only_specs.is_empty() {
                &scoped_refs
            } else {
                &header_only_specs
            },
            40,
        )
        .await
        {
            resolved.extend(hop2_resolved);
        }
    }

    let mut outputs = Vec::with_capacity(chunk_ranges_1based.len());
    for (chunk_syms, file_ranges) in per_chunk_symbols.into_iter().zip(per_chunk_ranges) {
        let mut range_map: LineRangeMap = BTreeMap::new();
        for sym in &chunk_syms {
            if let Some((def_path, start, end)) = resolved.get(sym) {
                add_range(&mut range_map, def_path.clone(), *start, *end);
            }
            if let Some(nested_syms) = hop1_to_hop2.get(sym) {
                for nsym in nested_syms {
                    if let Some((def_path, start, end)) = resolved.get(nsym) {
                        add_range(&mut range_map, def_path.clone(), *start, *end);
                    }
                }
            }
        }
        outputs.push(
            render_range_map_with_budget(
                &range_map,
                &mut snapshot,
                &file_ranges,
                max_chars_per_chunk,
            )
            .await?,
        );
    }

    Ok(outputs)
}

fn is_valid_c_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 4
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn is_likely_prototype_declaration(path_str: &str, line_content: &str, sym: &str) -> bool {
    let trimmed = line_content.trim();
    if trimmed.starts_with("extern ") || trimmed.starts_with("EXPORT_SYMBOL") {
        return true;
    }
    if trimmed.ends_with(';')
        && !trimmed.contains('=')
        && !trimmed.starts_with("return ")
        && !trimmed.starts_with("if ")
        && !trimmed.starts_with("while ")
        && let Some(pos) = trimmed.find(sym)
    {
        let before = trimmed[..pos].trim();
        let after = trimmed[pos + sym.len()..].trim_start();
        if after.starts_with('(')
            && !before.is_empty()
            && before
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b' ' | b'\t' | b'*'))
        {
            return true;
        }
        if path_str.ends_with(".h") && before.is_empty() && after.starts_with('(') {
            return false;
        }
    }
    false
}

fn build_external_caller_pathspecs(file_path: &str) -> Vec<String> {
    let mut specs: BTreeSet<String> = build_chunk_prefetch_pathspecs(file_path)
        .into_iter()
        .collect();
    specs.insert("*.rs".to_string());
    if file_path.starts_with("rust/") || file_path.ends_with(".rs") {
        specs.insert("rust/".to_string());
    }
    let parts: Vec<&str> = file_path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 3 && parts[0] == "arch" {
        match parts[2] {
            "kernel" => {
                specs.insert("kernel/".to_string());
            }
            "mm" => {
                specs.insert("mm/".to_string());
            }
            "net" => {
                specs.insert("net/".to_string());
            }
            _ => {}
        }
    }
    specs.into_iter().collect()
}

/// Prefetches 1-hop external call-site and vtable-registration windows for non-`static`
/// functions defined in `file_path` at `target_sha`, returning `(whole_file_callers, per_chunk_callers)`.
pub async fn prefetch_external_callers_for_chunks(
    repository: &Path,
    target_sha: &str,
    file_path: &str,
    per_chunk_exported_fns: &[Vec<String>],
    max_file_chars: usize,
    max_chars_per_chunk: usize,
) -> Result<(String, Vec<String>)> {
    if per_chunk_exported_fns.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let mut union_syms = BTreeSet::new();
    for chunk_fns in per_chunk_exported_fns {
        for sym in chunk_fns {
            if is_valid_c_ident(sym) {
                union_syms.insert(sym.clone());
            }
        }
    }
    if union_syms.is_empty() {
        return Ok((
            String::new(),
            vec![String::new(); per_chunk_exported_fns.len()],
        ));
    }

    let mut snapshot = SourceSnapshot::new(repository, target_sha).await?;
    let all_syms: Vec<String> = union_syms.into_iter().take(60).collect();
    let pathspecs = build_external_caller_pathspecs(file_path);
    let revision_prefix = format!("{}:", snapshot.sha);
    let mut hits_by_sym: HashMap<String, Vec<(PathBuf, usize)>> = HashMap::new();

    for batch in all_syms.chunks(35) {
        let mut cmd = crate::git_cmd::in_dir_async(repository);
        crate::toolbox::git_grep::apply_grep_threads(&mut cmd);
        cmd.args([
            "-c",
            "safe.bareRepository=all",
            "grep",
            "--full-name",
            "--no-color",
            "-z",
            "-n",
            "-I",
            "-F",
            "-w",
        ]);
        for sym in batch {
            cmd.arg("-e").arg(sym);
        }
        cmd.arg(&snapshot.sha)
            .arg("--")
            .args(&pathspecs)
            .kill_on_drop(true);

        let output = match cmd.output().await {
            Ok(o) => o,
            Err(e) => return Err(anyhow!("Failed to run git grep for external callers: {e}")),
        };
        if !output.status.success() && output.status.code() != Some(1) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("git grep for external callers failed: {stderr}"));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let Some(rest_line) = line.strip_prefix(&revision_prefix) else {
                continue;
            };
            let Some((path_str, rest)) = rest_line.split_once('\0') else {
                continue;
            };
            if path_str == file_path || !is_prefetchable_source_file(path_str) {
                continue;
            }
            let Some((line_num_str, line_content)) = rest.split_once('\0') else {
                continue;
            };
            let Ok(line_1based) = line_num_str.parse::<usize>() else {
                continue;
            };
            let line_0 = line_1based.saturating_sub(1);
            for sym in batch {
                if line_matches_symbol(line_content, sym)
                    && !is_likely_prototype_declaration(path_str, line_content, sym)
                {
                    let entry = hits_by_sym.entry(sym.clone()).or_default();
                    if entry.len() < 8 {
                        entry.push((PathBuf::from(path_str), line_0));
                    }
                }
            }
        }
    }

    for hits in hits_by_sym.values_mut() {
        hits.sort_by_key(|(p, line)| {
            let is_hdr = p.to_string_lossy().ends_with(".h");
            (usize::from(is_hdr), p.clone(), *line)
        });
        hits.truncate(3);
    }

    let empty_modified = HashMap::new();
    let mut whole_map: LineRangeMap = BTreeMap::new();
    for hits in hits_by_sym.values() {
        for (path, line_0) in hits {
            add_range(
                &mut whole_map,
                path.clone(),
                line_0.saturating_sub(5),
                line_0 + 7,
            );
        }
    }
    let whole_rendered =
        render_range_map_with_budget(&whole_map, &mut snapshot, &empty_modified, max_file_chars)
            .await?;

    let mut per_chunk_rendered = Vec::with_capacity(per_chunk_exported_fns.len());
    for chunk_fns in per_chunk_exported_fns {
        let mut chunk_map: LineRangeMap = BTreeMap::new();
        for sym in chunk_fns {
            if let Some(hits) = hits_by_sym.get(sym) {
                for (path, line_0) in hits {
                    add_range(
                        &mut chunk_map,
                        path.clone(),
                        line_0.saturating_sub(5),
                        line_0 + 7,
                    );
                }
            }
        }
        if chunk_map.is_empty() {
            per_chunk_rendered.push(String::new());
        } else {
            per_chunk_rendered.push(
                render_range_map_with_budget(
                    &chunk_map,
                    &mut snapshot,
                    &empty_modified,
                    max_chars_per_chunk,
                )
                .await?,
            );
        }
    }

    Ok((whole_rendered, per_chunk_rendered))
}

fn extract_file_struct_member_types_in_tree(
    tree: &tree_sitter::Tree,
    source_code: &str,
) -> HashMap<String, HashSet<String>> {
    let mut map: HashMap<String, HashSet<String>> = HashMap::new();
    let bytes = source_code.as_bytes();

    fn collect_type_idents(n: Node<'_>, src: &[u8], out: &mut HashSet<String>) {
        if n.kind() == "type_identifier"
            && let Ok(txt) = n.utf8_text(src)
        {
            let s = txt.trim();
            if s.len() >= 3 && !is_common_c_word(s) {
                out.insert(s.to_string());
            }
        }
        let mut cursor = n.walk();
        for child in n.children(&mut cursor) {
            collect_type_idents(child, src, out);
        }
    }

    fn walk_defs(n: Node<'_>, src: &[u8], map: &mut HashMap<String, HashSet<String>>) {
        match n.kind() {
            "function_definition" => {}
            "struct_specifier" | "union_specifier" => {
                if let Some(body) = n.child_by_field_name("body")
                    && let Some(name_node) = n.child_by_field_name("name")
                    && let Ok(name) = name_node.utf8_text(src)
                {
                    let mut members = HashSet::new();
                    collect_type_idents(body, src, &mut members);
                    members.remove(name.trim());
                    if !members.is_empty() {
                        map.entry(name.trim().to_string())
                            .or_default()
                            .extend(members);
                    }
                }
            }
            "type_definition" => {
                if let Some(ty) = n.child_by_field_name("type") {
                    walk_defs(ty, src, map);
                }
            }
            "preproc_if" | "preproc_ifdef" | "preproc_elif" | "preproc_else"
            | "translation_unit" | "declaration" => {
                let mut cursor = n.walk();
                for child in n.children(&mut cursor) {
                    walk_defs(child, src, map);
                }
            }
            _ => {}
        }
    }

    walk_defs(tree.root_node(), bytes, &mut map);
    map
}

fn build_chunk_prefetch_pathspecs(file_path: &str) -> Vec<String> {
    let parts: Vec<&str> = file_path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 1 {
        return PREFETCH_GREP_PATHSPECS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
    }

    let mut specs = BTreeSet::new();
    specs.insert("*.h".to_string());
    if let Some((parent, _)) = file_path.rsplit_once('/')
        && !parent.is_empty()
    {
        specs.insert(format!("{parent}/"));
        if let Some((grandparent, _)) = parent.rsplit_once('/')
            && !grandparent.is_empty()
            && !matches!(
                grandparent,
                "drivers" | "fs" | "arch" | "sound" | "tools" | "samples"
            )
        {
            specs.insert(format!("{grandparent}/"));
        }
    }
    if file_path.contains("/kvm/") || file_path.starts_with("virt/kvm/") {
        specs.insert("virt/kvm/".to_string());
    }
    specs.into_iter().collect()
}

async fn resolve_symbol_definitions(
    repository: &Path,
    snapshot: &mut SourceSnapshot<'_>,
    symbols: &[String],
    caller_dirs: &HashSet<&str>,
    exclude_file: Option<&Path>,
) -> Result<BTreeMap<String, (PathBuf, usize, usize)>> {
    resolve_symbol_definitions_with_pathspecs(
        repository,
        snapshot,
        symbols,
        caller_dirs,
        exclude_file,
        PREFETCH_GREP_PATHSPECS,
        50,
    )
    .await
}

async fn resolve_symbol_definitions_with_pathspecs(
    repository: &Path,
    snapshot: &mut SourceSnapshot<'_>,
    symbols: &[String],
    caller_dirs: &HashSet<&str>,
    exclude_file: Option<&Path>,
    pathspecs: &[&str],
    batch_size: usize,
) -> Result<BTreeMap<String, (PathBuf, usize, usize)>> {
    let mut resolved = BTreeMap::new();
    if symbols.is_empty() {
        return Ok(resolved);
    }

    let effective_batch_size = batch_size.max(1);
    let mut candidates: BTreeMap<String, (Vec<(PathBuf, u64)>, Vec<(PathBuf, u64)>)> =
        BTreeMap::new();
    let revision_prefix = format!("{}:", snapshot.sha);

    for batch in symbols.chunks(effective_batch_size) {
        let regex_pattern = format!(
            "^((struct|class|enum|union)\\s+(?:GTY\\s*\\(\\(.*?\\)\\)\\s+)?({0})\\b|#define\\s+({0})\\b|([a-zA-Z_][a-zA-Z0-9_ \\t*:<>]+\\s+)?({0})\\s*\\()",
            batch.join("|")
        );

        let mut cmd = crate::git_cmd::in_dir_async(repository);
        crate::toolbox::git_grep::apply_grep_threads(&mut cmd);
        cmd.args(["-c", "safe.bareRepository=all"])
            .arg("grep")
            .arg("--full-name")
            .arg("--no-color")
            .arg("-z")
            .arg("-n")
            .arg("-I")
            .arg("-P")
            .arg("-e")
            .arg(&regex_pattern)
            .arg(&snapshot.sha)
            .arg("--")
            .args(pathspecs)
            .kill_on_drop(true);

        let output = match cmd.output().await {
            Ok(o) => o,
            Err(e) => return Err(anyhow!("Failed to run git grep: {}", e)),
        };

        if !output.status.success() && output.status.code() != Some(1) {
            // git grep returns exit status 1 if no matches are found, which is not a hard error.
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("git grep failed: {}", stderr));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some(line) = line.strip_prefix(&revision_prefix)
                && let Some((path_str, rest)) = line.split_once('\0')
                && let Some((line_num_str, line_content)) = rest.split_once('\0')
                && let Ok(line_num) = line_num_str.parse::<u64>()
            {
                let path = PathBuf::from(path_str);
                if exclude_file.is_some_and(|ex| ex == path.as_path())
                    || !is_external_hit_allowed(path_str, caller_dirs)
                {
                    continue;
                }

                let rel = path_str;
                let hit_noisy = is_noisy_tree(rel);
                let has_non_noisy_caller = caller_dirs
                    .iter()
                    .any(|d| !d.is_empty() && !is_noisy_tree(&format!("{d}/")));
                let is_priority = rel.starts_with("include/")
                    || (!hit_noisy
                        && caller_dirs.iter().any(|d| {
                            rel.starts_with(d) && rel.as_bytes().get(d.len()) == Some(&b'/')
                        }))
                    || (hit_noisy
                        && !has_non_noisy_caller
                        && caller_dirs.iter().any(|d| {
                            rel.starts_with(d)
                                && rel.as_bytes().get(d.len()) == Some(&b'/')
                                && is_noisy_tree(&format!("{d}/"))
                        }));

                for sym in batch {
                    if line_matches_symbol(line_content, sym) {
                        let (general, priority) = candidates
                            .entry(sym.clone())
                            .or_insert_with(|| (Vec::new(), Vec::new()));

                        if is_priority {
                            if priority.len() < 32 {
                                priority.push((path.clone(), line_num));
                            }
                        } else if general.len() < 32 {
                            general.push((path.clone(), line_num));
                        }
                    }
                }
            }
        }
    }

    for (sym, (general, priority)) in candidates {
        let mut hits = priority;
        hits.extend(general);
        if let Some((path, start, end)) =
            best_definition_range(&sym, &hits, snapshot, caller_dirs).await?
        {
            resolved.insert(sym, (path, start, end));
        }
    }

    Ok(resolved)
}

/// Merge overlapping or adjacent ranges (within `gap` lines).
fn merge_ranges(ranges: &BTreeSet<(usize, usize)>, gap: usize) -> Vec<(usize, usize)> {
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for &(start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 + gap + 1 {
                last.1 = std::cmp::max(last.1, end);
            } else {
                merged.push((start, end));
            }
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn format_numbered_block(lines: &[&str], start: usize, end: usize) -> String {
    if end >= start && start < lines.len() {
        let clamped_end = std::cmp::min(end, lines.len().saturating_sub(1));
        lines[start..=clamped_end]
            .iter()
            .enumerate()
            .map(|(idx, line)| format!("{}: {}", start + idx + 1, line))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    }
}

/// Render the collected line ranges into the final prefetch context string.
/// Modified files are rendered first (higher priority when nearing budget).
async fn render_range_map_with_budget(
    range_map: &LineRangeMap,
    snapshot: &mut SourceSnapshot<'_>,
    modified_files: &HashMap<String, Vec<(usize, usize)>>,
    max_chars: usize,
) -> Result<String> {
    let mut output = String::new();
    let mut current_chars = 0;

    let modified_paths: HashSet<PathBuf> = modified_files.keys().map(PathBuf::from).collect();

    // Render modified files first, then definition-only files.
    let mut ordered_files: Vec<&PathBuf> = range_map.keys().collect();
    ordered_files.sort_by_key(|p| if modified_paths.contains(*p) { 0 } else { 1 });

    for file_path in ordered_files {
        let Some(ranges) = range_map.get(file_path) else {
            continue;
        };
        let (content, tree) = snapshot.read_with_c_tree(file_path).await?;
        if snapshot.is_binary(file_path) {
            continue;
        }
        let lines: Vec<&str> = content.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let relative = file_path.to_string_lossy();

        let merged = merge_ranges(ranges, 3);

        for &(start, end) in &merged {
            let clamped_end = std::cmp::min(end, lines.len().saturating_sub(1));
            if start > clamped_end {
                continue;
            }

            let names = tree
                .as_deref()
                .map(|t| extract_defined_names_in_tree(t, &content, start, clamped_end))
                .unwrap_or_default();
            if output.is_empty() {
                output.push_str(&format!("Source revision: {}\n\n", snapshot.sha));
                current_chars = output.len();
            }
            let header = if names.len() == 1
                && let Some(name) = names.into_iter().next()
            {
                format!("--- {}:{} ({}) ---\n", relative, start + 1, name)
            } else {
                format!("--- {}:{} ---\n", relative, start + 1)
            };

            let block = format_numbered_block(&lines, start, clamped_end);

            if current_chars + header.len() + block.len() + 1 > max_chars {
                output.push_str("\n... (Context prefetch limits reached)\n");
                return Ok(output);
            }

            output.push_str(&header);
            output.push_str(&block);
            output.push('\n');
            current_chars += header.len() + block.len() + 1;
        }
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// Tree-sitter helpers
// ---------------------------------------------------------------------------

/// Collect line ranges of all top-level definitions that overlap a diff range.
/// Returns complete, parseable definitions (functions, structs, enums, etc.)
/// rather than walking up to a single enclosing block.
fn overlapping_definitions(
    source_code: &str,
    start_line: usize,
    end_line: usize,
) -> Vec<(usize, usize)> {
    let Some(tree) = parse_c_tree(source_code) else {
        return vec![];
    };
    overlapping_definitions_in_tree(&tree, start_line, end_line)
}

fn overlapping_definitions_in_tree(
    tree: &tree_sitter::Tree,
    start_line: usize,
    end_line: usize,
) -> Vec<(usize, usize)> {
    let target_kinds = [
        "function_definition",
        "struct_specifier",
        "enum_specifier",
        "union_specifier",
        "declaration",
        "type_definition",
        "preproc_def",
        "preproc_function_def",
    ];

    // Iterate root children (top-down) rather than walking up from the diff point.
    // Walking up finds only one enclosing block and misses sibling definitions
    // that also overlap the diff range.
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut ranges = Vec::new();
    for child in root.children(&mut cursor) {
        if child.end_position().row < start_line || child.start_position().row > end_line {
            continue;
        }
        if !target_kinds.contains(&child.kind()) {
            continue;
        }
        let blk_start = child.start_position().row;
        let blk_end = child.end_position().row;
        let line_count = blk_end.saturating_sub(blk_start);
        if line_count > 200 {
            let clamped_start = start_line.max(blk_start);
            let clamped_end = end_line.min(blk_end);
            let center = clamped_start.midpoint(clamped_end);
            ranges.push((
                center.saturating_sub(100),
                std::cmp::min(center.saturating_add(100), blk_end),
            ));
        } else {
            ranges.push((blk_start, blk_end));
        }
    }
    ranges
}

/// Returns (block_text, symbol_name) for the first overlapping definition.
pub fn extract_enclosing_block(
    source_code: &str,
    start_line: usize,
    end_line: usize,
) -> Option<(String, Option<String>)> {
    let defs = overlapping_definitions(source_code, start_line, end_line);
    let &(blk_start, blk_end) = defs.first()?;
    let lines: Vec<&str> = source_code.lines().collect();
    let clamped_end = std::cmp::min(blk_end, lines.len().saturating_sub(1));
    let text = if clamped_end >= blk_start && blk_start < lines.len() {
        lines[blk_start..=clamped_end].join("\n")
    } else {
        return None;
    };

    let names = extract_defined_names(source_code, blk_start, clamped_end);
    let name = if names.len() == 1 {
        names.into_iter().next()
    } else {
        None
    };
    Some((text, name))
}

// ---------------------------------------------------------------------------
// Git grep + tree-sitter symbol lookup
// ---------------------------------------------------------------------------

const PREFETCH_GREP_PATHSPECS: &[&str] = &[
    "*.c", "*.h", "*.rs", "*.cc", "*.cpp", "*.cxx", "*.C", "*.hh", "*.hpp", "*.tcc", "*.inc",
    "*.def", "*.pd", "*.f90", "*.F90", "*.java", "*.py", "*.md",
];

fn has_prefetchable_source_extension(file: &str) -> bool {
    const SOURCE_EXTS: &[&str] = &[
        ".c", ".h", ".rs", ".cc", ".cpp", ".cxx", ".C", ".hh", ".hpp", ".tcc", ".inc", ".def",
        ".pd", ".f90", ".F90", ".java", ".py",
    ];
    if SOURCE_EXTS.iter().any(|ext| file.ends_with(ext)) {
        return true;
    }
    // GCC RTL machine description files live under gcc/config/ or gcc/*.md.
    file.starts_with("gcc/") && file.ends_with(".md")
}

fn is_c_parseable_file(file: &str) -> bool {
    const C_EXTS: &[&str] = &[
        ".c", ".h", ".cc", ".cpp", ".cxx", ".C", ".hh", ".hpp", ".tcc",
    ];
    C_EXTS.iter().any(|ext| file.ends_with(ext))
}

fn is_binary_extension(file: &str) -> bool {
    const BIN_EXTS: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".gif", ".ico", ".bmp", ".webp", ".pdf", ".bin", ".o", ".so",
        ".a", ".gz", ".bz2", ".xz", ".zst", ".zip", ".tar", ".woff", ".woff2", ".ttf", ".otf",
        ".elf", ".wasm", ".pyc", ".class", ".jar", ".dtb",
    ];
    let lower = file.to_ascii_lowercase();
    BIN_EXTS.iter().any(|ext| lower.ends_with(ext))
}

/// Rejects empty, absolute, trailing-slash, NUL, or relative-traversal paths
/// so `git ls-tree` only ever inspects a single normalized repo-relative entry.
fn is_valid_prefetch_path(file: &str) -> bool {
    !file.is_empty()
        && !file.starts_with('/')
        && !file.ends_with('/')
        && !file.contains('\0')
        && file
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Files modified directly by the patch are never skipped via `is_noisy_tree` so changes
/// under `tools/`, `scripts/`, `Kconfig`, `Makefile`, etc. always receive context.
fn is_prefetchable_modified_file(file: &str) -> bool {
    is_valid_prefetch_path(file) && !is_binary_extension(file)
}

// These directories contain userspace reimplementations of kernel primitives
// (e.g. tools/virtio/ringtest/ has a toy spin_lock) that shadow the real
// definitions and provide no signal for patch review.
fn is_prefetchable_source_file(file: &str) -> bool {
    if is_noisy_tree(file) {
        return false;
    }
    has_prefetchable_source_extension(file)
}

/// Returns the depth (in path segments) of the noisy container root for `dir`,
/// or `None` when `dir` is not inside a noisy tree.
///
/// Examples:
/// - `tools/...` -> `Some(1)`
/// - `tools/testing/...` -> `Some(2)`
/// - `tools/testing/selftests/...` -> `Some(3)`
/// - `gcc/testsuite/...` -> `Some(2)` (`testsuite` is the 2nd segment)
fn noisy_tree_root_depth(dir: &str) -> Option<usize> {
    if !is_noisy_tree(&format!("{dir}/")) {
        return None;
    }
    if let Some(idx) = dir.split('/').position(|seg| seg == "testsuite") {
        return Some(idx + 1);
    }
    if dir == "tools/testing/selftests" || dir.starts_with("tools/testing/selftests/") {
        return Some(3);
    }
    if dir == "tools/testing" || dir.starts_with("tools/testing/") {
        return Some(2);
    }
    Some(1)
}

/// Allows external grep hits inside a noisy tree (e.g. `tools/objtool/` or `scripts/mod/`)
/// only when the patch itself modifies files inside that same noisy subtree.
fn is_external_hit_allowed(path_str: &str, caller_dirs: &HashSet<&str>) -> bool {
    if !has_prefetchable_source_extension(path_str) {
        return false;
    }
    if !is_noisy_tree(path_str) {
        return true;
    }
    let hit_dir = path_str.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    caller_dirs.iter().any(|&caller_dir| {
        if caller_dir.is_empty() {
            return false;
        }
        // A non-noisy parent directory (such as `gcc/` or `a/b/`) must never unlock
        // nested noisy subtrees like `gcc/testsuite/...`.
        let Some(root_depth) = noisy_tree_root_depth(caller_dir) else {
            return false;
        };
        let caller_depth = caller_dir.split('/').count();
        if caller_depth <= root_depth {
            // Files sitting directly in a noisy container root (`tools/`, `gcc/testsuite/`,
            // `tools/testing/`, `tools/testing/selftests/`) only allow peers in that exact dir.
            return hit_dir == caller_dir;
        }
        let common = common_prefix_len(hit_dir, caller_dir);
        common > root_depth
    })
}

fn is_cpp_source_or_header(file: &str) -> bool {
    const CPP_EXTS: &[&str] = &[".cc", ".cpp", ".cxx", ".C", ".hh", ".hpp", ".tcc", ".h"];
    CPP_EXTS.iter().any(|ext| file.ends_with(ext))
}

fn is_c_or_cpp_impl_file(file: &str) -> bool {
    const IMPL_EXTS: &[&str] = &[".c", ".cc", ".cpp", ".cxx", ".C"];
    IMPL_EXTS.iter().any(|ext| file.ends_with(ext))
}

fn is_non_c_dsl_or_table_file(file: &str) -> bool {
    const DSL_EXTS: &[&str] = &[".inc", ".def", ".pd", ".f90", ".F90", ".java", ".py"];
    DSL_EXTS.iter().any(|ext| file.ends_with(ext))
        || (file.starts_with("gcc/") && file.ends_with(".md"))
}

fn is_noisy_tree(path_str: &str) -> bool {
    const NOISY_PREFIXES: &[&str] = &[
        "tools/",
        "samples/",
        "Documentation/",
        "scripts/",
        "LICENSES/",
        "testsuite/",
    ];
    NOISY_PREFIXES.iter().any(|p| path_str.starts_with(p))
        || path_str.contains("/testsuite/")
        || path_str.ends_with("ChangeLog")
        || path_str.contains("/ChangeLog")
}

fn line_matches_symbol(line: &str, sym: &str) -> bool {
    let bytes = line.as_bytes();
    let sym_bytes = sym.as_bytes();
    let mut i = 0;
    while let Some(pos) = line[i..].find(sym) {
        let start = i + pos;
        let end = start + sym_bytes.len();
        let before_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        i = end;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Score a candidate definition block from tree-sitter. Higher is better.
/// 0 means "not actually a definition" (forward decl, parameter name, etc.).
fn score_definition_node(node: Node<'_>, sym: &str, source: &[u8]) -> i32 {
    let kind = node.kind();
    let names_symbol = |field: &str| {
        node.child_by_field_name(field)
            .and_then(|n| n.utf8_text(source).ok())
            .map(|t| t == sym)
            .unwrap_or(false)
    };
    let has_body = node.child_by_field_name("body").is_some();

    match kind {
        "struct_specifier" | "union_specifier" | "enum_specifier" => {
            if !names_symbol("name") {
                return 0;
            }
            if has_body { 100 } else { 0 }
        }
        "function_definition" => {
            let declared = function_name(node, source);
            if declared.as_deref() != Some(sym) {
                return 0;
            }
            if has_body { 90 } else { 0 }
        }
        "preproc_def" | "preproc_function_def" if names_symbol("name") => 70,
        "preproc_def" | "preproc_function_def" => 0,
        "type_definition" if typedef_names_match(node, sym, source) => 80,
        "type_definition" => 0,
        _ => 0,
    }
}

fn function_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let mut cur = node.child_by_field_name("declarator")?;
    loop {
        match cur.kind() {
            "identifier" => return cur.utf8_text(source).ok().map(str::to_string),
            "function_declarator" | "pointer_declarator" | "parenthesized_declarator" => {
                cur = cur.child_by_field_name("declarator")?;
            }
            _ => return None,
        }
    }
}

fn typedef_names_match(node: Node<'_>, sym: &str, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "type_identifier" && child.utf8_text(source).ok() == Some(sym) {
            return true;
        }
    }
    false
}

/// Pick the highest-scoring definition across all Git grep candidates for `sym`.
/// Total score = definition kind score + proximity score.
async fn best_definition_range(
    sym: &str,
    hits: &[(PathBuf, u64)],
    snapshot: &mut SourceSnapshot<'_>,
    caller_dirs: &HashSet<&str>,
) -> Result<Option<(PathBuf, usize, usize)>> {
    let mut tree_sitter_checked = HashSet::new();
    let mut tree_sitter_matched = HashSet::new();
    let mut best: Option<(i32, PathBuf, usize, usize)> = None;

    for (path, line) in hits {
        if tree_sitter_matched.contains(path) {
            continue;
        }
        let (content, tree) = snapshot.read_with_c_tree(path).await?;
        let rel_path = path.to_string_lossy();
        let Ok(line_usize) = usize::try_from(*line) else {
            continue;
        };
        let line_0 = line_usize.saturating_sub(1);
        let ts_scored = if tree_sitter_checked.insert(path.clone()) {
            tree.as_deref()
                .and_then(|t| score_best_in_tree_for_sym(t, &content, sym))
        } else {
            None
        };
        let (def_score, is_static, start, end) = if let Some(scored) = ts_scored {
            tree_sitter_matched.insert(path.clone());
            scored
        } else if let Some(cpp_scored) = cpp_fallback_definition_range(&rel_path, &content, line_0)
        {
            cpp_scored
        } else if is_non_c_dsl_or_table_file(&rel_path) {
            let total_lines = content.lines().count();
            if total_lines == 0 {
                continue;
            }
            let start = line_0.saturating_sub(5);
            let end = line_0.saturating_add(35).min(total_lines.saturating_sub(1));
            (60, false, start, end)
        } else {
            continue;
        };
        if def_score == 0 {
            continue;
        }
        let score = def_score + proximity_score(&rel_path, is_static, caller_dirs);
        match &best {
            Some((best_score, _, _, _)) if *best_score >= score => {}
            _ => best = Some((score, path.clone(), start, end)),
        }
    }
    Ok(best.map(|(_, p, s, e)| (p, s, e)))
}

/// Fallback definition range scorer for C++ constructs (`class`, derived
/// `struct : Base`, templates, and `Class::method` definitions) that
/// `tree-sitter-c` cannot parse into valid C AST definition nodes.
///
/// Rejects forward declarations (`class Foo;`) and function prototypes
/// (`void foo(int);`) by requiring an opening `{` before any `;`.
fn cpp_fallback_definition_range(
    rel_path: &str,
    content: &str,
    line_0: usize,
) -> Option<(i32, bool, usize, usize)> {
    if !is_cpp_source_or_header(rel_path) {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let hit_trimmed = lines.get(line_0)?.trim_start();
    let prev_trimmed = line_0
        .checked_sub(1)
        .and_then(|i| lines.get(i))
        .map(|l| l.trim_start())
        .unwrap_or("");

    // Shared `.h` headers are also used by plain C code, where `tree-sitter-c`
    // already scores all valid C definitions and returns `None` only on forward
    // declarations/prototypes or unparsed C++ syntax. Restrict `.h` fallback to
    // lines using C++-specific syntax or `GTY((...))` annotations.
    if rel_path.ends_with(".h") && !line_has_cpp_or_gty_syntax(hit_trimmed, prev_trimmed) {
        return None;
    }

    let (open_row, open_col) = find_open_brace_before_semicolon(&lines, line_0, 15)?;
    let max_end = (line_0 + 200).min(lines.len().saturating_sub(1));
    let end_row = find_matching_close_brace(&lines, open_row, open_col, max_end);
    let start_row = if line_0 > 0 && prev_trimmed.starts_with("template") {
        line_0 - 1
    } else {
        line_0
    };
    let is_type_def = ["class ", "struct ", "union ", "enum "]
        .iter()
        .any(|kw| hit_trimmed.starts_with(kw));
    let score = if is_type_def { 100 } else { 90 };
    let is_static = hit_trimmed.starts_with("static ");
    Some((score, is_static, start_row, end_row))
}

fn line_has_cpp_or_gty_syntax(hit_trimmed: &str, prev_trimmed: &str) -> bool {
    hit_trimmed.starts_with("class ")
        || hit_trimmed.starts_with("template")
        || prev_trimmed.starts_with("template")
        || hit_trimmed.contains("::")
        || hit_trimmed.contains("GTY")
        || ((hit_trimmed.starts_with("struct ") || hit_trimmed.contains(" struct "))
            && hit_trimmed.contains(':'))
}

/// Scans non-comment, non-literal code tokens across `lines[start_row..=end_row]`,
/// starting at `start_col` on `start_row`, invoking `on_byte(row, col, byte)` until
/// it returns `Some(T)`.
fn scan_code_bytes<T>(
    lines: &[&str],
    start_row: usize,
    start_col: usize,
    end_row: usize,
    mut on_byte: impl FnMut(usize, usize, u8) -> Option<T>,
) -> Option<T> {
    let mut in_block_comment = false;
    for (row, line_str) in lines.iter().enumerate().take(end_row + 1).skip(start_row) {
        let bytes = line_str.as_bytes();
        let mut col = if row == start_row { start_col } else { 0 };
        while col < bytes.len() {
            if in_block_comment {
                if col + 1 < bytes.len() && bytes[col] == b'*' && bytes[col + 1] == b'/' {
                    in_block_comment = false;
                    col += 2;
                } else {
                    col += 1;
                }
                continue;
            }
            if col + 1 < bytes.len() && bytes[col] == b'/' && bytes[col + 1] == b'/' {
                break;
            }
            if col + 1 < bytes.len() && bytes[col] == b'/' && bytes[col + 1] == b'*' {
                in_block_comment = true;
                col += 2;
                continue;
            }
            if bytes[col] == b'"' || bytes[col] == b'\'' {
                let quote = bytes[col];
                col += 1;
                while col < bytes.len() {
                    if bytes[col] == b'\\' {
                        col += 2;
                    } else if bytes[col] == quote {
                        col += 1;
                        break;
                    } else {
                        col += 1;
                    }
                }
                continue;
            }
            if let Some(done) = on_byte(row, col, bytes[col]) {
                return Some(done);
            }
            col += 1;
        }
    }
    None
}

fn find_open_brace_before_semicolon(
    lines: &[&str],
    line_0: usize,
    max_lines: usize,
) -> Option<(usize, usize)> {
    let end_row = (line_0 + max_lines).min(lines.len()).saturating_sub(1);
    scan_code_bytes(lines, line_0, 0, end_row, |row, col, b| match b {
        b';' => Some(None),
        b'{' => Some(Some((row, col))),
        _ => None,
    })
    .flatten()
}

fn find_matching_close_brace(
    lines: &[&str],
    open_row: usize,
    open_col: usize,
    max_end: usize,
) -> usize {
    let mut depth: i32 = 0;
    scan_code_bytes(lines, open_row, open_col, max_end, |row, _, b| match b {
        b'{' => {
            depth += 1;
            None
        }
        b'}' => {
            depth -= 1;
            (depth == 0).then_some(row)
        }
        _ => None,
    })
    .unwrap_or(max_end)
}

fn proximity_score(def_path: &str, is_static: bool, caller_dirs: &HashSet<&str>) -> i32 {
    // On mixed commits touching both core code and a noisy harness/test directory,
    // never let noisy-tree mocks/stubs outrank canonical core or `include/` definitions.
    let has_non_noisy_caller = caller_dirs
        .iter()
        .any(|d| !d.is_empty() && !is_noisy_tree(&format!("{d}/")));
    if is_noisy_tree(def_path) && has_non_noisy_caller {
        return if is_static && is_c_or_cpp_impl_file(def_path) {
            -200
        } else {
            -50
        };
    }

    // Static C/C++ implementation definitions outside caller directories are
    // almost certainly wrong-file matches (e.g. mkregtable.c reimplements list_add_tail).
    if is_static && is_c_or_cpp_impl_file(def_path) {
        let def_dir = def_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        if !caller_dirs.contains(def_dir) {
            return -200;
        }
    }

    let def_dir = def_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");

    if caller_dirs.contains(def_dir) {
        return 50;
    }

    if def_path.starts_with("include/") {
        return 40;
    }

    // Fall back to longest common path prefix with any caller directory.
    let best_common = caller_dirs
        .iter()
        .map(|cd| common_prefix_len(def_dir, cd))
        .max()
        .unwrap_or(0);

    best_common as i32
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(x, y)| x == y)
        .count()
}

/// Find the highest-scoring definition of `sym` in a parsed C AST.
/// Returns (score, is_static, start_line, end_line).
fn score_best_in_tree_for_sym(
    tree: &tree_sitter::Tree,
    content: &str,
    sym: &str,
) -> Option<(i32, bool, usize, usize)> {
    let source = content.as_bytes();

    let mut best: Option<(i32, Node)> = None;
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let score = score_definition_node(node, sym, source);
        if score > 0 {
            match &best {
                Some((b, _)) if *b >= score => {}
                _ => best = Some((score, node)),
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    let (score, node) = best?;
    let is_static = has_static_storage(node, source);
    let start = node.start_position().row;
    let end = node.end_position().row;
    let line_count = end.saturating_sub(start);
    if line_count > 200 {
        Some((score, is_static, start, std::cmp::min(start + 200, end)))
    } else {
        Some((score, is_static, start, end))
    }
}

fn has_static_storage(node: Node<'_>, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "storage_class_specifier"
            && child.utf8_text(source).ok() == Some("static")
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Symbol extraction helpers
// ---------------------------------------------------------------------------

fn is_common_c_word(word: &str) -> bool {
    const COMMON: &[&str] = &[
        "int", "char", "void", "long", "short", "unsigned", "signed", "struct", "union", "enum",
        "typedef", "static", "const", "volatile", "if", "else", "for", "while", "do", "switch",
        "case", "default", "return", "break", "continue", "goto", "sizeof", "true", "false",
        "NULL", "inline", "extern", "register", "auto", "restrict", "u8", "u16", "u32", "u64",
        "s8", "s16", "s32", "s64", "uint8_t", "uint16_t", "uint32_t", "uint64_t", "int8_t",
        "int16_t", "int32_t", "int64_t", "bool", "size_t", "ssize_t", "pid_t", "uid_t", "gid_t",
        "off_t", "ret", "err", "len", "size", "res", "tmp", "val", "ptr", "idx", "out",
    ];
    COMMON.contains(&word)
}

/// Identifies types that are only used as opaque containers in the modified files.
///
/// A type is "opaque" if, across all modified files:
///   - no variable of that type has any member accessed (`var->member`, `var.member`,
///     or `Type::member`), OR
///   - every accessed member name contains "priv"
fn find_opaque_types(
    types: &HashSet<String>,
    file_ranges: &HashMap<String, Vec<(usize, usize)>>,
    snapshot: &SourceSnapshot<'_>,
) -> HashSet<String> {
    if types.is_empty() {
        return HashSet::new();
    }

    let mut type_members: HashMap<&str, HashSet<String>> = HashMap::new();
    for t in types {
        type_members.insert(t, HashSet::new());
    }

    let ptr_decl_re = Regex::new(
        r"\b(?:(?:const|volatile)\s+)*(?:(?:struct|class|union)\s+)?([A-Za-z_]\w*)\s*(?:const\s*)?(?:\*+|&+)\s*([A-Za-z_]\w*)\b",
    )
    .unwrap();
    let val_decl_re = Regex::new(
        r"\b(?:(?:const|volatile)\s+)*(?:(?:struct|class|union)\s+)?([A-Za-z_]\w*)\s+([A-Za-z_]\w*)\s*[;=,)\[(]",
    )
    .unwrap();
    let scoped_re = Regex::new(r"\b([A-Za-z_]\w*)\s*::\s*(\w+)").unwrap();
    let member_access_re = Regex::new(r"\b([A-Za-z_]\w*)\s*(?:->|\.)\s*(\w+)").unwrap();

    for file in file_ranges.keys() {
        let Some(content) = snapshot.blobs.get(Path::new(file)) else {
            continue;
        };
        let content = content.as_ref();

        let mut var_to_types: HashMap<&str, HashSet<&str>> = HashMap::new();
        for decl_re in [&ptr_decl_re, &val_decl_re] {
            for cap in decl_re.captures_iter(content) {
                let Some(type_match) = cap.get(1) else {
                    continue;
                };
                let Some(var_match) = cap.get(2) else {
                    continue;
                };
                let type_name = type_match.as_str();
                let var_name = var_match.as_str();
                if type_members.contains_key(type_name) && !is_common_c_word(var_name) {
                    var_to_types.entry(var_name).or_default().insert(type_name);
                }
            }
        }

        for cap in scoped_re.captures_iter(content) {
            if let Some(members) = type_members.get_mut(&cap[1]) {
                members.insert(cap[2].to_string());
            }
        }

        if !var_to_types.is_empty() {
            for cap in member_access_re.captures_iter(content) {
                if let Some(bound_types) = var_to_types.get(&cap[1]) {
                    let member = &cap[2];
                    for &typ in bound_types {
                        if let Some(members) = type_members.get_mut(typ) {
                            members.insert(member.to_string());
                        }
                    }
                }
            }
        }
    }

    type_members
        .into_iter()
        .filter(|(_, members)| members.is_empty() || members.iter().all(|m| m.contains("priv")))
        .map(|(t, _)| t.to_string())
        .collect()
}

/// Collects the names of all function/struct/enum/union definitions that overlap
/// the given line range.
fn extract_defined_names(source_code: &str, start_line: usize, end_line: usize) -> HashSet<String> {
    let Some(tree) = parse_c_tree(source_code) else {
        return HashSet::new();
    };
    extract_defined_names_in_tree(&tree, source_code, start_line, end_line)
}

fn extract_defined_names_in_tree(
    tree: &tree_sitter::Tree,
    source_code: &str,
    start_line: usize,
    end_line: usize,
) -> HashSet<String> {
    let mut names = HashSet::new();
    let source = source_code.as_bytes();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.end_position().row < start_line || child.start_position().row > end_line {
            continue;
        }
        let name = match child.kind() {
            "function_definition" => function_name(child, source),
            "struct_specifier" | "enum_specifier" | "union_specifier" => child
                .child_by_field_name("name")
                .and_then(|n| n.utf8_text(source).ok())
                .map(str::to_string),
            _ => None,
        };
        if let Some(n) = name {
            names.insert(n);
        }
    }
    names
}

/// Extracts function call names from modified lines using tree-sitter.
fn extract_called_functions_in_tree(
    tree: &tree_sitter::Tree,
    source_code: &str,
    diff_ranges: &[(usize, usize)],
) -> HashSet<String> {
    let mut funcs = HashSet::new();
    let source = source_code.as_bytes();

    fn collect_calls(
        node: Node<'_>,
        source: &[u8],
        diff_ranges: &[(usize, usize)],
        out: &mut HashSet<String>,
    ) {
        if node.kind() == "call_expression" {
            let row = node.start_position().row;
            let in_diff = diff_ranges.iter().any(|&(s, e)| row >= s && row <= e);
            if in_diff && let Some(func) = node.child_by_field_name("function") {
                // Skip field_expression (e.g. obj->method) — only direct calls.
                if func.kind() == "identifier"
                    && let Ok(name) = func.utf8_text(source)
                    && name.len() >= 3
                    && !is_common_c_word(name)
                {
                    out.insert(name.to_string());
                }
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            collect_calls(child, source, diff_ranges, out);
        }
    }

    collect_calls(tree.root_node(), source, diff_ranges, &mut funcs);
    funcs
}

/// Extracts C type names referenced within (and around) the modified line range.
pub fn extract_type_names(
    source_code: &str,
    start_line: usize,
    end_line: usize,
) -> HashSet<String> {
    let Some(tree) = parse_c_tree(source_code) else {
        return HashSet::new();
    };
    extract_type_names_in_tree(&tree, source_code, start_line, end_line)
}

fn extract_type_names_in_tree(
    tree: &tree_sitter::Tree,
    source_code: &str,
    start_line: usize,
    end_line: usize,
) -> HashSet<String> {
    let mut types = HashSet::new();
    let root_node = tree.root_node();
    let start_point = Point::new(start_line, 0);
    let end_point = Point::new(end_line, usize::MAX);

    let Some(mut scope) = root_node.descendant_for_point_range(start_point, end_point) else {
        return types;
    };

    let target_kinds = [
        "function_definition",
        "struct_specifier",
        "union_specifier",
        "enum_specifier",
        "type_definition",
    ];
    // Walk up from the diff range to find the enclosing definition. If we hit
    // root (file-scope code), we restrict type extraction to just the diff lines
    // to avoid pulling types from unrelated functions in the same file.
    let hit_root = loop {
        if target_kinds.contains(&scope.kind()) {
            break false;
        }
        match scope.parent() {
            Some(p) => scope = p,
            None => break true,
        }
    };

    fn walk(n: Node<'_>, src: &[u8], out: &mut HashSet<String>, bounds: Option<(usize, usize)>) {
        if let Some((lo, hi)) = bounds
            && (n.end_position().row < lo || n.start_position().row > hi)
        {
            return;
        }
        if n.kind() == "type_identifier"
            && let Ok(text) = n.utf8_text(src)
        {
            let s = text.to_string();
            if s.len() >= 3 && !is_common_c_word(&s) {
                out.insert(s);
            }
        }
        let mut cursor = n.walk();
        for child in n.children(&mut cursor) {
            walk(child, src, out, bounds);
        }
    }
    // Also restrict for struct/union scopes (huge headers like netdevice.h) and
    // when the parse tree has errors (scope is unreliable, fall back to range).
    let bounds = if hit_root
        || scope.kind() == "struct_specifier"
        || scope.kind() == "union_specifier"
        || scope.has_error()
    {
        Some((start_line, end_line))
    } else {
        None
    };
    walk(scope, source_code.as_bytes(), &mut types, bounds);
    types
}

#[cfg(test)]
mod revision_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_diff_ranges() {
        let diff = r#"
--- a/file.c
+++ b/file.c
@@ -10,2 +10,4 @@
 context
+new line 1
+new line 2
 context
@@ -50,0 +52,1 @@
+new line 3
"#;
        let ranges = parse_diff_ranges(diff);
        assert_eq!(ranges.len(), 1);
        let file_ranges = ranges.get("file.c").unwrap();
        assert_eq!(file_ranges.len(), 2);
        assert_eq!(file_ranges[0], (9, 12)); // 0-based: 10->9, count 4 -> 9,10,11,12 -> end 12
        assert_eq!(file_ranges[1], (51, 51)); // 0-based: 52->51, count 1 -> 51
    }

    #[test]
    fn test_extract_enclosing_block() {
        let source_code = r#"#include <stdio.h>

int main() {
    int a = 1;
    // target line 4 (0-based)
    printf("hello");
    return 0;
}

struct MyStruct {
    int x;
};
"#;
        let (block_main, name_main) = extract_enclosing_block(source_code, 4, 4).unwrap();
        assert!(block_main.starts_with("int main() {"));
        assert!(block_main.ends_with("return 0;\n}"));
        assert_eq!(name_main.as_deref(), Some("main"));

        let (block_struct, name_struct) = extract_enclosing_block(source_code, 10, 10).unwrap();
        assert!(block_struct.starts_with("struct MyStruct"));
        assert_eq!(name_struct.as_deref(), Some("MyStruct"));
    }

    #[test]
    fn test_merge_ranges() {
        let mut ranges = BTreeSet::new();
        ranges.insert((10, 20));
        ranges.insert((22, 30)); // gap of 1 — merges with gap=3
        ranges.insert((50, 60)); // gap of 19 — does not merge
        let merged = merge_ranges(&ranges, 3);
        assert_eq!(merged, vec![(10, 30), (50, 60)]);
    }

    #[test]
    fn test_is_prefetchable_source_file() {
        assert!(is_prefetchable_source_file("mm/page_alloc.c"));
        assert!(is_prefetchable_source_file("gcc/tree-vect-stmts.cc"));
        assert!(is_prefetchable_source_file(
            "src/java.base/share/classes/java/lang/String.java"
        ));
        assert!(is_prefetchable_source_file("Lib/asyncio/base_events.py"));
        assert!(is_prefetchable_source_file("gcc/match.pd"));
        assert!(is_prefetchable_source_file("gcc/config/i386/i386.md"));
        assert!(is_prefetchable_source_file("gcc/fortran/resolve.f90"));
        assert!(!is_prefetchable_source_file("README.md"));
        assert!(!is_prefetchable_source_file("Documentation/foo.md"));
        assert!(!is_prefetchable_source_file(
            "gcc/testsuite/gcc.dg/pr12345.c"
        ));
        assert!(!is_prefetchable_source_file("gcc/ChangeLog"));

        assert!(PREFETCH_GREP_PATHSPECS.contains(&"*.pd"));
        assert!(PREFETCH_GREP_PATHSPECS.contains(&"*.f90"));
        assert!(PREFETCH_GREP_PATHSPECS.contains(&"*.F90"));
        assert!(PREFETCH_GREP_PATHSPECS.contains(&"*.java"));
        assert!(PREFETCH_GREP_PATHSPECS.contains(&"*.py"));
        assert!(PREFETCH_GREP_PATHSPECS.contains(&"*.md"));
        assert!(is_non_c_dsl_or_table_file(
            "src/java.base/share/classes/java/lang/String.java"
        ));
        assert!(is_non_c_dsl_or_table_file("Lib/asyncio/base_events.py"));
        assert!(is_non_c_dsl_or_table_file("gcc/match.pd"));
        assert!(is_non_c_dsl_or_table_file("gcc/config/i386/i386.md"));
        assert!(is_non_c_dsl_or_table_file("gcc/fortran/resolve.f90"));
        assert!(!is_non_c_dsl_or_table_file("gcc/tree-vect-stmts.cc"));
    }

    #[test]
    fn test_find_opaque_types_single_pass_member_detection() {
        let types: HashSet<String> = [
            "OpaqueHandle",
            "PrivOnlyBox",
            "UsedStruct",
            "UsedByValue",
            "ScopedClass",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();

        let mut file_ranges = HashMap::new();
        file_ranges.insert("gcc/foo.cc".to_string(), vec![(0, 20)]);

        let mut blobs = HashMap::new();
        blobs.insert(
            PathBuf::from("gcc/foo.cc"),
            Arc::<str>::from(
                r#"
void f(const struct OpaqueHandle *handle, struct PrivOnlyBox *box_ptr) {
    struct UsedStruct *item = get_item();
    struct UsedStruct *item = get_other_item();
    UsedByValue local_val = make_val();
    pass_along(handle);
    use_priv(box_ptr->priv_data);
    item->count += 1;
    local_val.field = ScopedClass::static_member;
}
"#,
            ),
        );
        let snapshot = SourceSnapshot {
            repository: Path::new("."),
            sha: "0".repeat(40),
            blobs,
            binary_paths: HashSet::new(),
            trees: HashMap::new(),
        };

        let opaque = find_opaque_types(&types, &file_ranges, &snapshot);
        assert!(opaque.contains("OpaqueHandle"));
        assert!(opaque.contains("PrivOnlyBox"));
        assert!(!opaque.contains("UsedStruct"));
        assert!(!opaque.contains("UsedByValue"));
        assert!(!opaque.contains("ScopedClass"));
    }

    #[tokio::test]
    async fn test_chunk_prefetch_chained_local_member_and_rust_external_callers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        let run_git = |args: &[&str]| {
            let out = crate::git_cmd::in_dir(repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);

        std::fs::create_dir_all(repo.join("include/linux"))?;
        std::fs::create_dir_all(repo.join("drivers/foo"))?;
        std::fs::create_dir_all(repo.join("rust/kernel"))?;

        std::fs::write(
            repo.join("include/linux/ext_sub.h"),
            "struct ext_sub_state {\n\tint nested_flag;\n};\n",
        )?;
        std::fs::write(
            repo.join("drivers/foo/core.c"),
            "struct local_ctx {\n\tstruct ext_sub_state sub;\n};\n\nint foo_export_entry(struct local_ctx *ctx)\n{\n\treturn ctx->sub.nested_flag;\n}\n",
        )?;
        std::fs::write(
            repo.join("rust/kernel/foo_wrap.rs"),
            "pub fn invoke_foo(ptr: *mut core::ffi::c_void) -> i32 {\n    unsafe { foo_export_entry(ptr) }\n}\n",
        )?;

        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "initial"]);
        let sha = run_git(&["rev-parse", "HEAD"]);

        // 1. Chained `ctx->sub.nested_flag` must retain `ext_sub_state` despite no standalone variable.
        let hdrs = prefetch_external_definitions_for_chunks(
            repo,
            &sha,
            "drivers/foo/core.c",
            &[(1, 8)],
            8_000,
        )
        .await?;
        assert_eq!(hdrs.len(), 1);
        assert!(
            hdrs[0].contains("struct ext_sub_state") && hdrs[0].contains("nested_flag"),
            "expected chained local container member struct in prefetched headers, got: {}",
            hdrs[0]
        );

        // 2. External caller in `.rs` file must be discovered by `prefetch_external_callers_for_chunks`.
        let (whole_callers, chunk_callers) = prefetch_external_callers_for_chunks(
            repo,
            &sha,
            "drivers/foo/core.c",
            &[vec!["foo_export_entry".to_string()]],
            8_000,
            4_000,
        )
        .await?;
        assert!(
            whole_callers.contains("rust/kernel/foo_wrap.rs")
                && whole_callers.contains("foo_export_entry"),
            "expected Rust external caller in whole_callers, got: {whole_callers}"
        );
        assert!(chunk_callers[0].contains("rust/kernel/foo_wrap.rs"));
        Ok(())
    }

    #[tokio::test]
    async fn test_source_snapshot_caches_c_tree_and_skips_rust_c_parse() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        let run_git = |args: &[&str]| {
            let out = crate::git_cmd::in_dir(repo).args(args).output().unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);

        std::fs::write(repo.join("foo.c"), "int foo(void) { return 1; }\n")?;
        std::fs::write(
            repo.join("bar.rs"),
            "pub fn bar<'a>(s: &'a str) -> &'a str { s }\n",
        )?;
        run_git(&["add", "."]);
        run_git(&["-c", "commit.gpgsign=false", "commit", "-qm", "init"]);
        let sha = run_git(&["rev-parse", "HEAD"]);

        let mut snapshot = SourceSnapshot::new(repo, &sha).await?;
        let (_, tree1) = snapshot.read_with_c_tree(Path::new("foo.c")).await?;
        let (_, tree2) = snapshot.read_with_c_tree(Path::new("foo.c")).await?;
        let t1 = tree1.expect("C source should parse into a cached tree");
        let t2 = tree2.expect("second read should return cached tree");
        assert!(Arc::ptr_eq(&t1, &t2));

        let (_, rs_tree) = snapshot.read_with_c_tree(Path::new("bar.rs")).await?;
        assert!(
            rs_tree.is_none(),
            "Rust files must not be parsed with tree-sitter-c"
        );
        Ok(())
    }

    fn init_test_repo(repo: &Path) {
        let run = |args: &[&str]| {
            let out = crate::git_cmd::in_dir(repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
    }

    fn commit_test_repo(repo: &Path, msg: &str) -> String {
        let run = |args: &[&str]| {
            let out = crate::git_cmd::in_dir(repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["add", "--all"]);
        run(&["-c", "commit.gpgsign=false", "commit", "-qm", msg]);
        run(&["rev-parse", "HEAD"])
    }

    #[tokio::test]
    async fn test_prefetch_renders_1based_line_numbers_with_lean_scope() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        init_test_repo(repo);

        std::fs::write(
            repo.join("sample.c"),
            "static int untouched(void) { return 0; }\n\nint alpha(void)\n{\n    return 1;\n}\n",
        )?;
        let _base = commit_test_repo(repo, "base");

        std::fs::write(
            repo.join("sample.c"),
            "static int untouched(void) { return 0; }\n\nint alpha(void)\n{\n    return 2;\n}\n",
        )?;
        let target = commit_test_repo(repo, "update");
        let diff_out = crate::git_cmd::in_dir(repo)
            .args(["show", "--format=", &target])
            .output()?;
        let diff = String::from_utf8_lossy(&diff_out.stdout).to_string();

        let ctx = prefetch_context(repo, &target, &diff).await?;
        assert!(ctx.contains("3: int alpha(void)"), "got:\n{ctx}");
        assert!(ctx.contains("5:     return 2;"), "got:\n{ctx}");
        assert!(ctx.contains("6: }"), "got:\n{ctx}");
        assert!(
            !ctx.contains("untouched"),
            "lean prefetch must not dump untouched functions:\n{ctx}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_prefetch_never_skips_modified_noisy_tree_or_kconfig_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        init_test_repo(repo);

        std::fs::create_dir_all(repo.join("tools/objtool"))?;
        std::fs::create_dir_all(repo.join("tools/virtio/ringtest"))?;
        std::fs::create_dir_all(repo.join("scripts"))?;
        std::fs::create_dir_all(repo.join("drivers/foo"))?;

        std::fs::write(
            repo.join("tools/objtool/check.h"),
            "struct objtool_state {\n    int checked;\n};\n",
        )?;
        std::fs::write(
            repo.join("tools/objtool/check.c"),
            "#include \"check.h\"\nint check_fn(struct objtool_state *st) { return st->checked; }\n",
        )?;
        std::fs::write(
            repo.join("tools/virtio/ringtest/toy.c"),
            "int decoy_helper(void) { return 999; }\n",
        )?;
        std::fs::write(repo.join("scripts/build.sh"), "#!/bin/sh\necho old\n")?;
        std::fs::write(
            repo.join("drivers/foo/Kconfig"),
            "config FOO_DRV\n\tbool \"Foo\"\n",
        )?;
        let _base = commit_test_repo(repo, "base");

        std::fs::write(
            repo.join("tools/objtool/check.c"),
            "#include \"check.h\"\nextern int decoy_helper(void);\nint check_fn(struct objtool_state *st) { return st->checked + decoy_helper() + 1; }\n",
        )?;
        std::fs::write(repo.join("scripts/build.sh"), "#!/bin/sh\necho new\n")?;
        std::fs::write(
            repo.join("drivers/foo/Kconfig"),
            "config FOO_DRV\n\ttristate \"Foo\"\n",
        )?;
        let target = commit_test_repo(repo, "modify noisy trees and Kconfig");
        let diff_out = crate::git_cmd::in_dir(repo)
            .args(["show", "--format=", &target])
            .output()?;
        let diff = String::from_utf8_lossy(&diff_out.stdout).to_string();

        let ctx = prefetch_context(repo, &target, &diff).await?;
        assert!(
            ctx.contains("tools/objtool/check.c")
                && ctx.contains("st->checked + decoy_helper() + 1"),
            "modified file under tools/ must be prefetched:\n{ctx}"
        );
        assert!(
            ctx.contains("tools/objtool/check.h") && ctx.contains("struct objtool_state"),
            "sibling header inside modified tools/objtool subtree must resolve:\n{ctx}"
        );
        assert!(
            ctx.contains("scripts/build.sh") && ctx.contains("echo new"),
            "modified file under scripts/ must be prefetched:\n{ctx}"
        );
        assert!(
            ctx.contains("drivers/foo/Kconfig") && ctx.contains("tristate"),
            "modified Kconfig file must be prefetched:\n{ctx}"
        );
        assert!(
            !ctx.contains("tools/virtio/ringtest/toy.c"),
            "unrelated tools/ subtree must remain excluded even when referenced:\n{ctx}"
        );

        let mut caller_dirs = HashSet::new();
        caller_dirs.insert("mm");
        assert!(!is_external_hit_allowed(
            "tools/virtio/ringtest/toy.c",
            &caller_dirs
        ));
        // Non-noisy parent directories (`gcc/`, `a/b/`) must not admit nested `testsuite/` hits.
        let gcc_dirs: HashSet<&str> = ["gcc"].into_iter().collect();
        assert!(!is_external_hit_allowed(
            "gcc/testsuite/gcc.dg/pr12345.c",
            &gcc_dirs
        ));
        let depth2_dirs: HashSet<&str> = ["a/b"].into_iter().collect();
        assert!(!is_external_hit_allowed("a/b/testsuite/t.c", &depth2_dirs));
        // Top-level `tools/` caller must not unlock unrelated `tools/virtio/ringtest/`.
        let top_tools: HashSet<&str> = ["tools"].into_iter().collect();
        assert!(!is_external_hit_allowed(
            "tools/virtio/ringtest/toy.c",
            &top_tools
        ));
        assert!(is_external_hit_allowed("tools/helper.h", &top_tools));
        // Nested noisy caller inside `gcc/testsuite/gcc.dg` may see sibling test helpers
        // in `gcc.dg/`, but NOT unrelated suites like `gcc/testsuite/c-c++-common/`.
        let noisy_gcc_dirs: HashSet<&str> =
            ["gcc", "gcc/testsuite/gcc.dg/vect"].into_iter().collect();
        assert!(is_external_hit_allowed(
            "gcc/testsuite/gcc.dg/helper.h",
            &noisy_gcc_dirs
        ));
        assert!(!is_external_hit_allowed(
            "gcc/testsuite/c-c++-common/other.c",
            &noisy_gcc_dirs
        ));
        // Kselftest caller under `tools/testing/selftests/net` must not unlock
        // unrelated `tools/testing/vma/` or `tools/testing/selftests/bpf/`.
        let kselftest_dirs: HashSet<&str> = ["tools/testing/selftests/net"].into_iter().collect();
        assert!(is_external_hit_allowed(
            "tools/testing/selftests/net/helper.h",
            &kselftest_dirs
        ));
        assert!(!is_external_hit_allowed(
            "tools/testing/vma/vma.c",
            &kselftest_dirs
        ));
        assert!(!is_external_hit_allowed(
            "tools/testing/selftests/bpf/prog.c",
            &kselftest_dirs
        ));
        // On mixed commits (core + noisy harness), canonical `include/` must outrank
        // noisy-tree stubs in `proximity_score`.
        let mixed_dirs: HashSet<&str> = ["mm", "tools/testing/vma"].into_iter().collect();
        assert!(
            proximity_score("include/linux/mm.h", false, &mixed_dirs)
                > proximity_score("tools/testing/vma/vma_internal.h", false, &mixed_dirs)
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_prefetch_handles_non_utf8_latin1_and_binary_blobs_gracefully() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        init_test_repo(repo);

        let mut latin1_base =
            b"int latin_fn(void)\n{\n    /* Author: Ren\xe9 */\n    return 1;\n}\n".to_vec();
        std::fs::write(repo.join("latin.c"), &latin1_base)?;
        std::fs::write(repo.join("blob.dat"), [0u8, 1, 2, 0xff, 0, 42])?;
        let _base = commit_test_repo(repo, "base");

        latin1_base =
            b"int latin_fn(void)\n{\n    /* Author: Ren\xe9 */\n    return 2;\n}\n".to_vec();
        std::fs::write(repo.join("latin.c"), &latin1_base)?;
        std::fs::write(repo.join("blob.dat"), [0u8, 1, 2, 0xfe, 0, 99])?;
        let target = commit_test_repo(repo, "latin1 and binary");
        // Use `--text` so `blob.dat` emits `+++ b/blob.dat` and actually enters Phase 1
        // and exercises `SourceSnapshot::read` + `is_binary_bytes`.
        let diff_out = crate::git_cmd::in_dir(repo)
            .args(["show", "--text", "--format=", &target])
            .output()?;
        let diff = String::from_utf8_lossy(&diff_out.stdout).to_string();
        assert!(
            parse_diff_ranges(&diff).contains_key("blob.dat"),
            "test must exercise blob.dat through parse_diff_ranges"
        );

        let ctx = prefetch_context(repo, &target, &diff).await?;
        assert!(
            ctx.contains("latin.c") && ctx.contains("4:     return 2;"),
            "non-UTF-8 Latin-1 file must be prefetched lossily without failing:\n{ctx}"
        );
        assert!(
            ctx.contains("3:     /* Author: Ren\u{fffd} */"),
            "Latin-1 byte must be replaced lossily:\n{ctx}"
        );
        assert!(
            !ctx.contains("blob.dat"),
            "binary file containing NUL bytes must be skipped cleanly:\n{ctx}"
        );

        // Verify gitlink submodule entry (mode 160000) is skipped cleanly without aborting.
        let sub_sha = "1111111111111111111111111111111111111111";
        let add_gitlink = crate::git_cmd::in_dir(repo)
            .args([
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sub_sha},submod"),
            ])
            .output()?;
        assert!(add_gitlink.status.success());
        let sub_commit = crate::git_cmd::in_dir(repo)
            .args(["-c", "commit.gpgsign=false", "commit", "-qm", "add gitlink"])
            .output()?;
        assert!(sub_commit.status.success());
        let sub_target = String::from_utf8(
            crate::git_cmd::in_dir(repo)
                .args(["rev-parse", "HEAD"])
                .output()?
                .stdout,
        )?
        .trim()
        .to_string();
        let sub_diff = format!(
            "diff --git a/latin.c b/latin.c\n--- a/latin.c\n+++ b/latin.c\n@@ -1,5 +1,5 @@\n int latin_fn(void)\ndiff --git a/submod b/submod\n--- /dev/null\n+++ b/submod\n@@ -0,0 +1 @@\n+Subproject commit {sub_sha}\n"
        );
        let sub_ctx = prefetch_context(repo, &sub_target, &sub_diff).await?;
        assert!(
            sub_ctx.contains("latin.c") && !sub_ctx.contains("submod"),
            "gitlink submodule update must be skipped without aborting other files:\n{sub_ctx}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_prefetch_rejects_dot_and_directory_paths_in_ls_tree() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        init_test_repo(repo);

        std::fs::create_dir_all(repo.join("drivers"))?;
        std::fs::write(
            repo.join("drivers/real.c"),
            "int drv_fn(void)\n{\n    return 1;\n}\n",
        )?;
        std::fs::write(
            repo.join("alpha.c"),
            "int alpha_fn(void)\n{\n    return 7;\n}\n",
        )?;
        let target = commit_test_repo(repo, "dir test");

        assert!(!is_prefetchable_modified_file("."));
        assert!(!is_prefetchable_modified_file("drivers/"));
        assert!(!is_prefetchable_modified_file("./alpha.c"));
        assert!(!is_prefetchable_modified_file("../alpha.c"));
        assert!(is_prefetchable_modified_file("drivers/real.c"));

        // Malformed diff lines (`+++ b/.`, `+++ b/drivers/`, `+++ b/drivers`) must never
        // fetch or render an unrelated child blob under the directory header.
        let diff = "diff --git a/alpha.c b/alpha.c\n--- a/alpha.c\n+++ b/alpha.c\n@@ -1,4 +1,4 @@\n int alpha_fn(void)\n\
diff --git a/. b/.\n--- a/.\n+++ b/.\n@@ -1,1 +1,1 @@\n+x\n\
diff --git a/drivers/ b/drivers/\n--- a/drivers/\n+++ b/drivers/\n@@ -1,1 +1,1 @@\n+x\n\
diff --git a/drivers b/drivers\n--- a/drivers\n+++ b/drivers\n@@ -1,1 +1,1 @@\n+x\n";
        let ctx = prefetch_context(repo, &target, diff).await?;
        assert!(
            ctx.contains("alpha.c"),
            "valid file must still be prefetched:\n{ctx}"
        );
        assert!(
            !ctx.contains("drivers/real.c") && !ctx.contains("drv_fn"),
            "directory diff paths must not prefetch unrelated child blobs:\n{ctx}"
        );

        let mut snapshot = SourceSnapshot::new(repo, &target).await?;
        assert!(snapshot.read(Path::new(".")).await?.is_empty());
        assert!(snapshot.is_binary(Path::new(".")));
        assert!(snapshot.read(Path::new("drivers/")).await?.is_empty());
        assert!(snapshot.is_binary(Path::new("drivers/")));
        assert!(snapshot.read(Path::new("drivers")).await?.is_empty());
        assert!(snapshot.is_binary(Path::new("drivers")));

        // Trailing tabs (filenames with spaces / unified-diff timestamps) and `++ b/...`
        // lines inside hunk bodies must not abort prefetch for valid modified files.
        let tab_and_hunk_diff = "diff --git a/alpha.c b/alpha.c\n\
--- a/alpha.c\t2026-01-01 00:00:00\n\
+++ b/alpha.c\t2026-01-01 00:00:01\n\
@@ -1,4 +1,5 @@\n\
 int alpha_fn(void)\n\
 {\n\
+++ b/nonexistent_in_hunk\n\
     return 7;\n\
 }\n";
        let tab_ranges = parse_diff_ranges(tab_and_hunk_diff);
        assert!(tab_ranges.contains_key("alpha.c"));
        assert!(!tab_ranges.contains_key("nonexistent_in_hunk"));
        let tab_ctx = prefetch_context(repo, &target, tab_and_hunk_diff).await?;
        assert!(tab_ctx.contains("alpha.c"));
        Ok(())
    }
}
