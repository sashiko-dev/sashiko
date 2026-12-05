// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Offline documentation and hardware specification corpus builder (`sashiko docs build`).
//!
//! Reuses [`crate::toolbox::spec_tools`] for confined directory walks, TOC-leader
//! stripping, Markdown/plain-text/form-feed chunking, anchor extraction, and path
//! matching, and [`crate::git_cmd`] for isolated `git grep -p` code-bridge extraction.

use crate::git_cmd;
use crate::settings::ExternalDocSource;
use crate::toolbox::command::{
    TOOL_COMMAND_TIMEOUT, capped_output, capped_output_with_limit, for_each_line,
};
use crate::toolbox::spec_tools::{
    MAX_FILE_BYTES, MAX_TOTAL_DIR_BYTES, PathMatcher, SpecChunkRecord, chunk_document_text,
    collect_confined_doc_files, is_supported_text_extension,
};
use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// `sashiko docs` subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum DocsCommand {
    /// Index PDFs, text/Markdown directories, or single files into a JSON corpus
    /// with optional offline `register/macro -> C driver file & function` bridges.
    Build {
        /// Index a PDF datasheet via `pdftotext` (`SUBSYSTEM:PATHS:PDF`; repeatable).
        #[arg(long = "pdf", value_name = "SUBSYSTEM:PATHS:PDF")]
        pdfs: Vec<String>,

        /// Recursively index `.md`/`.txt`/`.rst`/`.adoc` files in a directory
        /// (`SUBSYSTEM:PATHS:DIR`; repeatable).
        #[arg(long = "dir", value_name = "SUBSYSTEM:PATHS:DIR")]
        dirs: Vec<String>,

        /// Index a single `.md`/`.txt`/`.rst`/`.adoc` file (`SUBSYSTEM:PATHS:FILE`; repeatable).
        #[arg(long = "file", value_name = "SUBSYSTEM:PATHS:FILE")]
        files: Vec<String>,

        /// Optional git repository (working tree or bare repo) used to build
        /// `register -> C file & function` bridges via `git grep -p`.
        #[arg(short = 'r', long = "repo", value_name = "REPO")]
        repo: Option<PathBuf>,

        /// Git revision to grep when `--repo` is set.
        #[arg(long, default_value = "HEAD")]
        rev: String,

        /// Optional local header/source directory scanned non-recursively for
        /// register bridges (repeatable).
        #[arg(long = "extra-source-dir", value_name = "DIR")]
        extra_source_dirs: Vec<PathBuf>,

        /// Output JSON corpus path consumed by `[[review.docs]]` or `--docs`.
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: PathBuf,
    },
}

/// Summary printed after a successful `sashiko docs build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSummary {
    pub chunks: usize,
    pub total_tokens: usize,
    pub bridged_chunks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSpecArg {
    subsystem: String,
    paths: Vec<String>,
    path: PathBuf,
}

/// Executes a `sashiko docs` subcommand.
pub async fn run(command: &DocsCommand) -> Result<()> {
    match command {
        DocsCommand::Build {
            pdfs,
            dirs,
            files,
            repo,
            rev,
            extra_source_dirs,
            output,
        } => {
            let summary = run_build(
                pdfs,
                dirs,
                files,
                repo.as_deref(),
                rev,
                extra_source_dirs,
                output,
            )
            .await?;
            println!(
                "Indexed {} chunks ({} tokens, {} code-bridged) -> {}",
                summary.chunks,
                summary.total_tokens,
                summary.bridged_chunks,
                output.display()
            );
            Ok(())
        }
    }
}

fn parse_nonempty_path(raw: &str, flag: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{flag}: path must not be empty");
    }
    Ok(PathBuf::from(trimmed))
}

fn require_nonempty_pathbuf(path: &Path, flag: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        bail!("{flag}: path must not be empty");
    }
    Ok(())
}

fn parse_spec_arg(raw: &str, flag: &str) -> Result<ParsedSpecArg> {
    let mut parts = raw.splitn(3, ':');
    let sub = parts
        .next()
        .ok_or_else(|| anyhow!("{flag}: expected 'SUBSYSTEM:PATHS:PATH', got {raw:?}"))?;
    let raw_paths = parts
        .next()
        .ok_or_else(|| anyhow!("{flag}: expected 'SUBSYSTEM:PATHS:PATH', got {raw:?}"))?;
    let raw_path = parts
        .next()
        .ok_or_else(|| anyhow!("{flag}: expected 'SUBSYSTEM:PATHS:PATH', got {raw:?}"))?;
    let paths = raw_paths
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let path = parse_nonempty_path(raw_path, flag)?;
    Ok(ParsedSpecArg {
        subsystem: sub.trim().to_string(),
        paths,
        path,
    })
}

fn require_path(path: &Path, expect_dir: bool, flag: &str) -> Result<()> {
    require_nonempty_pathbuf(path, flag)?;
    if expect_dir {
        if !path.is_dir() {
            bail!("{flag}: directory not found: {}", path.display());
        }
    } else if !path.is_file() {
        bail!("{flag}: file not found: {}", path.display());
    }
    Ok(())
}

fn validate_git_rev(rev: &str) -> Result<&str> {
    let trimmed = rev.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains('\0') {
        bail!("--rev: invalid git revision {rev:?}");
    }
    Ok(trimmed)
}

/// Validates that a repository pathspec is relative and safe to pass to `git grep`.
fn sanitize_git_pathspec(raw: &str) -> Option<String> {
    let stripped = raw.trim();
    let is_dir_pat = stripped.ends_with('/');
    let cleaned = stripped.trim_end_matches('/');
    if cleaned.is_empty()
        || cleaned == "*"
        || cleaned.contains('\0')
        || cleaned.starts_with('/')
        || cleaned.starts_with('-')
        || cleaned.starts_with(':')
    {
        return None;
    }
    let path = Path::new(cleaned);
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if !has_normal {
        return None;
    }
    // Literal directory pathspecs match subtrees in `git grep` directly, but a
    // glob directory pattern ending with `/` (such as `arch/*/crypto/`) needs a
    // trailing `/*` so `git grep` matches files inside the matched directories.
    if is_dir_pat && cleaned.contains(['*', '?', '[']) {
        Some(format!("{cleaned}/*"))
    } else {
        Some(cleaned.to_string())
    }
}

fn make_pseudo_source(arg: &ParsedSpecArg) -> ExternalDocSource {
    let name = if arg.subsystem.is_empty() {
        "spec".to_string()
    } else {
        arg.subsystem.clone()
    };
    ExternalDocSource {
        name,
        path: arg.path.to_string_lossy().into_owned(),
        stages: vec!["all".to_string()],
        prompt_hint: None,
        paths: arg.paths.clone(),
    }
}

/// Maximum extracted UTF-8 bytes accepted from `pdftotext` for one PDF input.
/// Matches `MAX_TOTAL_DIR_BYTES` (64 MiB), which `load_single_doc_source` also
/// enforces when loading generated JSON corpora.
const MAX_PDF_TEXT_BYTES: usize = MAX_TOTAL_DIR_BYTES as usize;

async fn run_bounded_pdftotext(
    cmd: &mut tokio::process::Command,
    label: &Path,
    max_bytes: usize,
    limit: std::time::Duration,
) -> Result<String> {
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(limit, capped_output_with_limit(cmd, max_bytes))
        .await
        .with_context(|| format!("pdftotext timed out after {limit:?} on {}", label.display()))?
        .with_context(|| {
            format!(
                "failed to run pdftotext on {} (install poppler-utils)",
                label.display()
            )
        })?;
    if out.stdout_capped {
        bail!(
            "pdftotext output for {} exceeded {} byte limit",
            label.display(),
            max_bytes
        );
    }
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "pdftotext failed on {} (exit {:?}): {}",
            label.display(),
            out.status.code(),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn index_pdf(arg: &ParsedSpecArg) -> Result<Vec<SpecChunkRecord>> {
    let canon_pdf = std::fs::canonicalize(&arg.path)
        .with_context(|| format!("failed to resolve PDF path {}", arg.path.display()))?;
    let mut cmd = tokio::process::Command::new("pdftotext");
    cmd.args(["-enc", "UTF-8", "-layout"])
        .arg(&canon_pdf)
        .arg("-");
    let text = run_bounded_pdftotext(
        &mut cmd,
        &canon_pdf,
        MAX_PDF_TEXT_BYTES,
        TOOL_COMMAND_TIMEOUT,
    )
    .await?;
    let file_name = canon_pdf
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spec.pdf")
        .to_string();
    let pseudo = make_pseudo_source(arg);
    let mut chunks =
        tokio::task::spawn_blocking(move || chunk_document_text(&pseudo, &file_name, &text).0)
            .await
            .context("PDF chunking task panicked")?;
    for ch in &mut chunks {
        ch.doc_source.clear();
    }
    Ok(chunks)
}

fn index_dir_blocking(arg: &ParsedSpecArg) -> Result<Vec<SpecChunkRecord>> {
    let canon_root = std::fs::canonicalize(&arg.path)
        .with_context(|| format!("failed to canonicalize directory {}", arg.path.display()))?;
    let mut files = Vec::new();
    collect_confined_doc_files(&canon_root, &canon_root, 0, &mut files)?;
    let pseudo = make_pseudo_source(arg);
    let mut out = Vec::new();
    let mut total_bytes = 0u64;

    for (rel_path, abs_path) in files {
        let meta = std::fs::metadata(&abs_path)
            .with_context(|| format!("failed to read metadata for {}", abs_path.display()))?;
        if total_bytes.saturating_add(meta.len()) > MAX_TOTAL_DIR_BYTES {
            tracing::warn!(
                "Directory {} reached {} byte limit; remaining files skipped",
                canon_root.display(),
                MAX_TOTAL_DIR_BYTES
            );
            break;
        }
        let raw = std::fs::read(&abs_path)
            .with_context(|| format!("failed to read {}", abs_path.display()))?;
        total_bytes = total_bytes.saturating_add(raw.len() as u64);
        let text = String::from_utf8_lossy(&raw);
        let (mut file_chunks, _) = chunk_document_text(&pseudo, &rel_path, &text);
        for ch in &mut file_chunks {
            ch.doc_source.clear();
        }
        out.extend(file_chunks);
    }
    Ok(out)
}

fn index_file_blocking(arg: &ParsedSpecArg) -> Result<Vec<SpecChunkRecord>> {
    if !is_supported_text_extension(&arg.path) {
        bail!(
            "--file: unsupported extension for {} (expected .md, .markdown, .txt, .rst, or .adoc)",
            arg.path.display()
        );
    }
    let meta = std::fs::metadata(&arg.path)
        .with_context(|| format!("cannot read {}", arg.path.display()))?;
    if meta.len() > MAX_FILE_BYTES {
        bail!(
            "--file: {} exceeds {} byte limit",
            arg.path.display(),
            MAX_FILE_BYTES
        );
    }
    let raw = std::fs::read(&arg.path)
        .with_context(|| format!("failed to read {}", arg.path.display()))?;
    let text = String::from_utf8_lossy(&raw);
    let file_name = arg
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spec.txt");
    let pseudo = make_pseudo_source(arg);
    let (mut chunks, _) = chunk_document_text(&pseudo, file_name, &text);
    for ch in &mut chunks {
        ch.doc_source.clear();
    }
    Ok(chunks)
}

/// Ensures every chunk in `chunks` has a globally unique `chunk_id`.
fn deduplicate_chunk_ids(chunks: &mut [SpecChunkRecord]) {
    let mut seen: HashSet<String> = HashSet::with_capacity(chunks.len());
    for ch in chunks.iter_mut() {
        if seen.insert(ch.chunk_id.clone()) {
            continue;
        }
        let base = ch.chunk_id.clone();
        let mut suffix = 2usize;
        while !seen.insert(format!("{base}#{suffix}")) {
            suffix += 1;
        }
        ch.chunk_id = format!("{base}#{suffix}");
    }
}

fn is_identifier_anchor(s: &str) -> bool {
    if s.len() < 5 {
        return false;
    }
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn extract_c_function_name(sig: &str) -> Option<String> {
    let trimmed = sig.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.ends_with(';') {
        return None;
    }
    // Reject variable initializers such as `static const u32 x = GENMASK(...)`
    // so macro names are never captured as enclosing function symbols.
    let has_assign_before_paren = match (trimmed.find('='), trimmed.find('(')) {
        (Some(eq), Some(lp)) => eq < lp,
        (Some(_), None) => true,
        _ => false,
    };
    if has_assign_before_paren {
        return None;
    }
    static FN_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = FN_RE.get_or_init(|| {
        regex::Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]{3,})\s*\(").expect("valid C function regex")
    });
    re.captures_iter(trimmed)
        .last()
        .and_then(|cap| cap.get(1))
        .map(|m| m.as_str().to_string())
}

/// Updates `cur_func_by_file` when a `git grep -p` match line itself begins at
/// column 0 (where git omits the `=` preheader line because it searches
/// strictly before the matching line for hunk headers).
fn update_func_from_match_line(
    cur_func_by_file: &mut HashMap<String, String>,
    fpath: &str,
    content: &str,
) {
    let Some(first) = content.chars().next() else {
        return;
    };
    if first.is_whitespace() || first == '/' || first == '*' {
        return;
    }
    if first == '#' {
        if content
            .strip_prefix("#define")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            cur_func_by_file.remove(fpath);
        }
        return;
    }
    if first == '}' {
        cur_func_by_file.remove(fpath);
        return;
    }
    // Preserve enclosing function on column-0 C goto labels (`err_out:`)
    // and unindented control-flow statements (`return ...;`, `goto ...;`, etc.).
    if let Some(first_tok) = content.split_whitespace().next() {
        if first_tok.ends_with(':') && !first_tok.ends_with("::") {
            return;
        }
        let kw = first_tok.trim_end_matches(['(', ';', ':']);
        if matches!(
            kw,
            "return"
                | "goto"
                | "break"
                | "continue"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
        ) {
            return;
        }
    }
    if let Some(fn_name) = extract_c_function_name(content) {
        cur_func_by_file.insert(fpath.to_string(), fn_name);
    } else {
        cur_func_by_file.remove(fpath);
    }
}

fn scan_tokens(text: &str) -> impl Iterator<Item = &str> {
    static TOK_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = TOK_RE.get_or_init(|| {
        regex::Regex::new(r"[A-Za-z_][A-Za-z0-9_]*|0x[0-9a-fA-F]+").expect("valid token regex")
    });
    re.find_iter(text).map(|m| m.as_str())
}

fn chunk_matches_repo_file(matchers: &[PathMatcher], repo_file: &str) -> bool {
    matchers.is_empty() || matchers.iter().any(|m| m.is_match(repo_file))
}

fn is_bare_git_repo(repo: &Path) -> bool {
    !repo.join(".git").exists() && repo.join("HEAD").is_file() && repo.join("objects").is_dir()
}

fn git_command_for_repo(canon_repo: &Path, is_bare: bool) -> tokio::process::Command {
    if is_bare {
        let mut cmd = git_cmd::detached_async();
        cmd.arg("--git-dir").arg(canon_repo);
        cmd
    } else {
        git_cmd::in_dir_async(canon_repo)
    }
}

/// Populates `bridged_files` and `bridged_symbols` on `chunks` by running
/// `git grep -I -w -p` against `repo_path` (working tree or bare repository)
/// and scanning optional confined local `extra_source_dirs`.
pub async fn build_code_bridge(
    chunks: &mut [SpecChunkRecord],
    repo_path: Option<&Path>,
    rev: &str,
    extra_source_dirs: &[PathBuf],
) -> Result<()> {
    let mut anchor_to_chunks: HashMap<String, Vec<usize>> = HashMap::new();
    let mut pathspecs: HashSet<String> = HashSet::new();
    let chunk_matchers: Vec<Vec<PathMatcher>> = chunks
        .iter()
        .map(|ch| ch.paths.iter().map(|p| PathMatcher::compile(p)).collect())
        .collect();

    for (idx, ch) in chunks.iter().enumerate() {
        for p in &ch.paths {
            if let Some(safe) = sanitize_git_pathspec(p) {
                pathspecs.insert(safe);
            }
        }
        for anc in &ch.anchors {
            if is_identifier_anchor(anc) {
                anchor_to_chunks.entry(anc.clone()).or_default().push(idx);
            }
        }
    }

    let mut specific_anchors: Vec<String> = anchor_to_chunks
        .iter()
        .filter(|(_, idxs)| idxs.len() <= 12)
        .map(|(anc, _)| anc.clone())
        .collect();
    specific_anchors.sort();
    let specific_anchor_set: HashSet<String> = specific_anchors.iter().cloned().collect();

    if let Some(repo) = repo_path {
        let valid_rev = validate_git_rev(rev)?;
        let canon_repo = std::fs::canonicalize(repo)
            .with_context(|| format!("failed to resolve --repo {}", repo.display()))?;
        let is_bare = is_bare_git_repo(&canon_repo);

        // Validate that --repo is a git repository and --rev resolves
        // even if pathspecs or anchors end up empty below.
        let mut verify_cmd = git_command_for_repo(&canon_repo, is_bare);
        verify_cmd.args(["rev-parse", "--verify", "--quiet", valid_rev]);
        let verify_out = capped_output(&mut verify_cmd)
            .await
            .with_context(|| format!("failed to run git rev-parse in {}", canon_repo.display()))?;
        if !verify_out.status.success() {
            let stderr = String::from_utf8_lossy(&verify_out.stderr);
            bail!(
                "--repo {} cannot resolve --rev {:?}: {}",
                canon_repo.display(),
                valid_rev,
                stderr.trim()
            );
        }

        if pathspecs.is_empty() {
            tracing::warn!(
                "--repo {} was provided, but no valid relative repository pathspecs were found across inputs (avoid empty, '*', or leading-'/' paths); skipping code bridging",
                canon_repo.display()
            );
        } else if specific_anchors.is_empty() {
            tracing::warn!(
                "--repo {} was provided, but no specific register/symbol anchors were extracted from the inputs; skipping code bridging",
                canon_repo.display()
            );
        } else {
            let mut sorted_pathspecs: Vec<String> = pathspecs.into_iter().collect();
            sorted_pathspecs.sort();

            let rev_prefix = format!("{valid_rev}:");

            for batch in specific_anchors.chunks(60) {
                let mut cmd = git_command_for_repo(&canon_repo, is_bare);
                cmd.args([
                    "-c",
                    "grep.heading=false",
                    "-c",
                    "grep.break=false",
                    "-c",
                    "grep.lineNumber=false",
                    "-c",
                    "grep.column=false",
                    "-c",
                    "grep.fullName=true",
                    "grep",
                    "-I",
                    "-F",
                    "-w",
                    "-p",
                ]);
                for anc in batch {
                    cmd.arg("-e").arg(anc);
                }
                cmd.arg(valid_rev).arg("--");
                for ps in &sorted_pathspecs {
                    cmd.arg(ps);
                }

                // Stream stdout line-by-line with bounded per-line/stderr memory
                // rather than buffering full `git grep` output in memory.
                let mut cur_func_by_file: HashMap<String, String> = HashMap::new();
                let out = for_each_line(&mut cmd, |line| {
                    let Some(rest) = line.strip_prefix(&rev_prefix) else {
                        return;
                    };
                    let eq_idx = rest.find('=');
                    let col_idx = rest.find(':');
                    // `git grep -p <rev>` formats function headers as `<rev>:<path>=<sig>`
                    // and matching lines as `<rev>:<path>:<content>`.
                    if let Some(eq) = eq_idx
                        && col_idx.is_none_or(|col| eq < col)
                    {
                        let fpath = &rest[..eq];
                        let sig = &rest[eq + 1..];
                        if let Some(fn_name) = extract_c_function_name(sig) {
                            cur_func_by_file.insert(fpath.to_string(), fn_name);
                        } else {
                            cur_func_by_file.remove(fpath);
                        }
                        return;
                    }
                    let Some(col) = col_idx else {
                        return;
                    };
                    let fpath = &rest[..col];
                    let content = &rest[col + 1..];
                    update_func_from_match_line(&mut cur_func_by_file, fpath, content);
                    let fn_name = cur_func_by_file.get(fpath).cloned();
                    for tok in scan_tokens(content) {
                        if !specific_anchor_set.contains(tok) {
                            continue;
                        }
                        let Some(cidxs) = anchor_to_chunks.get(tok) else {
                            continue;
                        };
                        for &cidx in cidxs {
                            if !chunk_matches_repo_file(&chunk_matchers[cidx], fpath) {
                                continue;
                            }
                            if chunks[cidx].bridged_files.len() < 25
                                && !chunks[cidx].bridged_files.iter().any(|f| f == fpath)
                            {
                                chunks[cidx].bridged_files.push(fpath.to_string());
                            }
                            if let Some(ref fname) = fn_name
                                && chunks[cidx].bridged_symbols.len() < 40
                                && !chunks[cidx].bridged_symbols.iter().any(|s| s == fname)
                            {
                                chunks[cidx].bridged_symbols.push(fname.clone());
                            }
                        }
                    }
                })
                .await
                .with_context(|| {
                    format!("failed to run git grep against {}", canon_repo.display())
                })?;
                let code = out.status.code().unwrap_or(-1);
                if code != 0 && code != 1 {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    bail!(
                        "git grep failed against {} (exit {code}): {}",
                        canon_repo.display(),
                        stderr.trim()
                    );
                }
            }
        }
    }

    if !extra_source_dirs.is_empty() && !specific_anchors.is_empty() {
        let extra_dirs = extra_source_dirs.to_vec();
        let specific_anchors_owned = specific_anchors;
        let matches: Vec<(String, Vec<String>)> = tokio::task::spawn_blocking(move || {
            scan_extra_source_dirs_blocking(&extra_dirs, &specific_anchors_owned)
        })
        .await
        .context("extra-source-dir scan task panicked")??;
        for (rel_name, matched_anchors) in matches {
            for anc in matched_anchors {
                if let Some(cidxs) = anchor_to_chunks.get(&anc) {
                    for &cidx in cidxs {
                        if chunks[cidx].bridged_files.len() < 25
                            && !chunks[cidx].bridged_files.iter().any(|f| f == &rel_name)
                        {
                            chunks[cidx].bridged_files.push(rel_name.clone());
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn scan_extra_source_dirs_blocking(
    extra_dirs: &[PathBuf],
    specific_anchors: &[String],
) -> Result<Vec<(String, Vec<String>)>> {
    let mut results = Vec::new();
    for dir in extra_dirs {
        let canon_root = std::fs::canonicalize(dir)
            .with_context(|| format!("cannot resolve --extra-source-dir {}", dir.display()))?;
        let read_dir = std::fs::read_dir(&canon_root)
            .with_context(|| format!("cannot list {}", canon_root.display()))?;
        let mut entries = Vec::new();
        for entry in read_dir {
            let entry =
                entry.with_context(|| format!("cannot read entry in {}", canon_root.display()))?;
            entries.push(entry.path());
        }
        entries.sort();

        for path in entries {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let sym_meta = std::fs::symlink_metadata(&path)
                .with_context(|| format!("cannot stat {}", path.display()))?;
            if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                continue;
            }
            if sym_meta.len() > MAX_FILE_BYTES {
                continue;
            }
            let is_c_src = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "h" | "c" | "cc"));
            if !is_c_src {
                continue;
            }
            let canon_child = path
                .canonicalize()
                .with_context(|| format!("cannot canonicalize {}", path.display()))?;
            if !canon_child.starts_with(&canon_root) {
                continue;
            }
            let raw = std::fs::read(&canon_child).with_context(|| {
                format!("cannot read extra source file {}", canon_child.display())
            })?;
            let text = String::from_utf8_lossy(&raw);
            let file_tokens: HashSet<&str> = scan_tokens(&text).collect();
            let matched: Vec<String> = specific_anchors
                .iter()
                .filter(|anc| file_tokens.contains(anc.as_str()))
                .cloned()
                .collect();
            if !matched.is_empty() {
                results.push((name.to_string(), matched));
            }
        }
    }
    Ok(results)
}

fn write_json_atomic(output: &Path, chunks: &[SpecChunkRecord]) -> Result<()> {
    write_json_atomic_with_limit(output, chunks, MAX_TOTAL_DIR_BYTES)
}

fn write_json_atomic_with_limit(
    output: &Path,
    chunks: &[SpecChunkRecord],
    max_bytes: u64,
) -> Result<()> {
    let payload = serde_json::to_string(chunks).context("failed to serialize corpus")?;
    let total_bytes = (payload.len() as u64).saturating_add(1);
    if total_bytes > max_bytes {
        bail!(
            "serialized JSON corpus is {} bytes, exceeding the {} byte loader limit; split inputs across multiple corpora and pass repeatable --docs or [[review.docs]] entries",
            total_bytes,
            max_bytes
        );
    }
    let parent = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create output directory {}", parent.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temp file in {}", parent.display()))?;
    tmp.write_all(payload.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.flush()?;
    tmp.persist(output).map_err(|e| {
        anyhow!(
            "failed to persist corpus to {}: {}",
            output.display(),
            e.error
        )
    })?;
    Ok(())
}

/// Runs the full offline documentation indexing pipeline and writes a JSON corpus.
pub async fn run_build(
    pdfs: &[String],
    dirs: &[String],
    files: &[String],
    repo: Option<&Path>,
    rev: &str,
    extra_source_dirs: &[PathBuf],
    output: &Path,
) -> Result<BuildSummary> {
    if pdfs.is_empty() && dirs.is_empty() && files.is_empty() {
        bail!("at least one --pdf, --dir, or --file input is required");
    }
    require_nonempty_pathbuf(output, "--output")?;
    if repo.is_some() {
        validate_git_rev(rev)?;
    }

    let parsed_pdfs: Vec<ParsedSpecArg> = pdfs
        .iter()
        .map(|s| parse_spec_arg(s, "--pdf"))
        .collect::<Result<_>>()?;
    let parsed_dirs: Vec<ParsedSpecArg> = dirs
        .iter()
        .map(|s| parse_spec_arg(s, "--dir"))
        .collect::<Result<_>>()?;
    let parsed_files: Vec<ParsedSpecArg> = files
        .iter()
        .map(|s| parse_spec_arg(s, "--file"))
        .collect::<Result<_>>()?;

    for p in &parsed_pdfs {
        require_path(&p.path, false, "--pdf")?;
    }
    for d in &parsed_dirs {
        require_path(&d.path, true, "--dir")?;
    }
    for f in &parsed_files {
        require_path(&f.path, false, "--file")?;
    }
    if let Some(tree) = repo {
        require_path(tree, true, "--repo")?;
    }
    for d in extra_source_dirs {
        require_path(d, true, "--extra-source-dir")?;
    }

    let mut chunks: Vec<SpecChunkRecord> = Vec::new();
    for arg in &parsed_pdfs {
        chunks.extend(index_pdf(arg).await?);
    }
    for arg in parsed_dirs {
        let dir_chunks = tokio::task::spawn_blocking(move || index_dir_blocking(&arg))
            .await
            .context("directory indexing task panicked")??;
        chunks.extend(dir_chunks);
    }
    for arg in parsed_files {
        let file_chunks = tokio::task::spawn_blocking(move || index_file_blocking(&arg))
            .await
            .context("file indexing task panicked")??;
        chunks.extend(file_chunks);
    }

    deduplicate_chunk_ids(&mut chunks);

    if repo.is_some() || !extra_source_dirs.is_empty() {
        build_code_bridge(&mut chunks, repo, rev, extra_source_dirs).await?;
    }

    let summary = BuildSummary {
        chunks: chunks.len(),
        total_tokens: chunks
            .iter()
            .fold(0usize, |acc, c| acc.saturating_add(c.tokens)),
        bridged_chunks: chunks
            .iter()
            .filter(|c| !c.bridged_files.is_empty() || !c.bridged_symbols.is_empty())
            .count(),
    };

    let output_owned = output.to_path_buf();
    tokio::task::spawn_blocking(move || write_json_atomic(&output_owned, &chunks))
        .await
        .context("corpus write task panicked")??;

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolbox::spec_tools::IndexedSpecCorpus;

    #[test]
    fn test_parse_spec_arg_and_sanitize_git_pathspec() {
        let parsed = parse_spec_arg(
            "PCIe Spec:drivers/pci/, include/linux/pci.h:/tmp/pcie.pdf",
            "--pdf",
        )
        .unwrap();
        assert_eq!(parsed.subsystem, "PCIe Spec");
        assert_eq!(parsed.paths, vec!["drivers/pci/", "include/linux/pci.h"]);
        assert_eq!(parsed.path, PathBuf::from("/tmp/pcie.pdf"));

        assert!(parse_spec_arg("missing_colons", "--pdf").is_err());
        assert!(parse_spec_arg("Sub:drivers/:", "--dir").is_err());
        assert!(parse_spec_arg("Sub:drivers/:   ", "--dir").is_err());

        assert_eq!(
            sanitize_git_pathspec("drivers/pci/"),
            Some("drivers/pci".to_string())
        );
        assert_eq!(
            sanitize_git_pathspec("arch/*/crypto/"),
            Some("arch/*/crypto/*".to_string())
        );
        assert_eq!(
            sanitize_git_pathspec("drivers/irqchip/irq-gic-v3*"),
            Some("drivers/irqchip/irq-gic-v3*".to_string())
        );
        assert_eq!(sanitize_git_pathspec("*"), None);
        assert_eq!(sanitize_git_pathspec("/etc/passwd"), None);
        assert_eq!(sanitize_git_pathspec("../escape"), None);
        assert_eq!(sanitize_git_pathspec("--option"), None);
    }

    #[test]
    fn test_deduplicate_chunk_ids_disambiguates_collisions() {
        let make = |id: &str| SpecChunkRecord {
            chunk_id: id.to_string(),
            subsystem: "Sub".to_string(),
            source_file: "a.txt".to_string(),
            section_title: "T".to_string(),
            page_range: "p.1".to_string(),
            paths: Vec::new(),
            symbols: Vec::new(),
            anchors: Vec::new(),
            bridged_files: Vec::new(),
            bridged_symbols: Vec::new(),
            tokens: 10,
            body: "body".to_string(),
            doc_source: String::new(),
            is_builtin_note: false,
        };
        let mut chunks = vec![make("dup-1"), make("dup-1"), make("dup-1")];
        deduplicate_chunk_ids(&mut chunks);
        let ids: Vec<&str> = chunks.iter().map(|c| c.chunk_id.as_str()).collect();
        assert_eq!(ids, vec!["dup-1", "dup-1#2", "dup-1#3"]);
    }

    #[tokio::test]
    async fn test_build_code_bridge_working_tree_bare_repo_globs_headers_and_extra_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(&work).unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
        ] {
            let out = git_cmd::in_dir_async(&work)
                .args(&args)
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        }

        let drv_dir = work.join("drivers/irqchip");
        std::fs::create_dir_all(&drv_dir).unwrap();
        // Include a Latin-1 byte and a trailing struct table after a function to verify
        // non-UTF-8 resilience and clearing of stale function headers on non-function blocks.
        let mut c_bytes = Vec::new();
        c_bytes.extend_from_slice(b"/* Caf");
        c_bytes.push(0xe9);
        c_bytes.extend_from_slice(
            concat!(
                " controller */\n",
                "int irq_gic_v3_configure_reg(int x)\n",
                "{\n",
                "    return GICD_CTLR_ARE_NS + COMMON_ANCHOR_TOK;\n",
                "}\n\n",
                "static const struct reg_desc gic_table[] = {\n",
                "    { .val = GICD_TABLE_ONLY_REG },\n",
                "};\n",
            )
            .as_bytes(),
        );
        std::fs::write(drv_dir.join("irq-gic-v3-its.c"), c_bytes).unwrap();

        let crypto_dir = work.join("arch/arm64/crypto");
        std::fs::create_dir_all(&crypto_dir).unwrap();
        std::fs::write(
            crypto_dir.join("aes.c"),
            "int arm64_aes_init(void)\n{\n    return AES_CTRL_REG;\n}\n",
        )
        .unwrap();

        let other_dir = work.join("drivers/other");
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(
            other_dir.join("other.c"),
            "int other_fn(void)\n{\n    return GICD_CTLR_ARE_NS;\n}\n",
        )
        .unwrap();

        let extra_dir = tmp.path().join("extra_headers");
        std::fs::create_dir_all(&extra_dir).unwrap();
        std::fs::write(
            extra_dir.join("vendor_regs.h"),
            "#define EXTRA_REG_MASK 0x1\n",
        )
        .unwrap();
        std::fs::write(extra_dir.join(".hidden.h"), "#define EXTRA_REG_MASK 0x2\n").unwrap();

        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "initial"]] {
            let out = git_cmd::in_dir_async(&work)
                .args(&args)
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        }

        let bare = tmp.path().join("repo.git");
        let clone_out = git_cmd::detached_async()
            .args(["clone", "--bare", "-q"])
            .arg(&work)
            .arg(&bare)
            .output()
            .await
            .unwrap();
        assert!(clone_out.status.success());

        // Verify bare repositories pass `--git-dir <repo>` explicitly (required under
        // protected `safe.bareRepository=explicit`, which git ignores in repo-local config).
        let bare_cmd = git_command_for_repo(&bare, is_bare_git_repo(&bare));
        let bare_args: Vec<_> = bare_cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            bare_args
                .windows(2)
                .any(|w| w[0] == "--git-dir" && w[1] == bare.to_string_lossy()),
            "expected explicit --git-dir for bare repo, got {bare_args:?}"
        );
        let work_cmd = git_command_for_repo(&work, is_bare_git_repo(&work));
        assert!(
            !work_cmd
                .as_std()
                .get_args()
                .any(|a| a.to_string_lossy() == "--git-dir"),
            "working tree command should anchor via current_dir rather than --git-dir"
        );

        // Configure hostile local git settings inside both repos to confirm `-c` overrides win.
        for (repo, is_bare) in [(&work, false), (&bare, true)] {
            for (k, v) in [
                ("grep.heading", "true"),
                ("grep.lineNumber", "true"),
                ("grep.column", "true"),
                ("color.grep", "always"),
            ] {
                let mut cmd = git_command_for_repo(repo, is_bare);
                let out = cmd.args(["config", k, v]).output().await.unwrap();
                assert!(out.status.success());
            }
        }

        let make_chunks = || {
            let mut out = vec![
                SpecChunkRecord {
                    chunk_id: "gic-1".to_string(),
                    subsystem: "GIC".to_string(),
                    source_file: "gic.md".to_string(),
                    section_title: "GICD_CTLR".to_string(),
                    page_range: "p.1".to_string(),
                    paths: vec![
                        "drivers/irqchip/irq-gic-v3*".to_string(),
                        "/etc/passwd".to_string(),
                        "../escape".to_string(),
                    ],
                    symbols: Vec::new(),
                    anchors: vec![
                        "GICD_CTLR_ARE_NS".to_string(),
                        "COMMON_ANCHOR_TOK".to_string(),
                    ],
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "GICD_CTLR_ARE_NS enables affinity routing.".to_string(),
                    doc_source: String::new(),
                    is_builtin_note: false,
                },
                SpecChunkRecord {
                    chunk_id: "gic-table".to_string(),
                    subsystem: "GIC".to_string(),
                    source_file: "gic.md".to_string(),
                    section_title: "GICD_TABLE".to_string(),
                    page_range: "p.2".to_string(),
                    paths: vec!["drivers/irqchip/".to_string()],
                    symbols: Vec::new(),
                    anchors: vec!["GICD_TABLE_ONLY_REG".to_string()],
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "GICD_TABLE_ONLY_REG in table.".to_string(),
                    doc_source: String::new(),
                    is_builtin_note: false,
                },
                SpecChunkRecord {
                    chunk_id: "crypto-glob".to_string(),
                    subsystem: "Crypto".to_string(),
                    source_file: "crypto.md".to_string(),
                    section_title: "AES_CTRL_REG".to_string(),
                    page_range: "p.1".to_string(),
                    paths: vec!["arch/*/crypto/".to_string()],
                    symbols: Vec::new(),
                    anchors: vec!["AES_CTRL_REG".to_string()],
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "AES_CTRL_REG trailing-slash glob test.".to_string(),
                    doc_source: String::new(),
                    is_builtin_note: false,
                },
                SpecChunkRecord {
                    chunk_id: "unrelated-1".to_string(),
                    subsystem: "Unrelated".to_string(),
                    source_file: "other.md".to_string(),
                    section_title: "Other".to_string(),
                    page_range: "p.1".to_string(),
                    paths: vec!["drivers/other/".to_string()],
                    symbols: Vec::new(),
                    anchors: vec!["GICD_CTLR_ARE_NS".to_string(), "EXTRA_REG_MASK".to_string()],
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "GICD_CTLR_ARE_NS and EXTRA_REG_MASK.".to_string(),
                    doc_source: String::new(),
                    is_builtin_note: false,
                },
            ];
            for i in 0..13 {
                out.push(SpecChunkRecord {
                    chunk_id: format!("common-{i}"),
                    subsystem: "Common".to_string(),
                    source_file: "common.md".to_string(),
                    section_title: format!("Common {i}"),
                    page_range: format!("p.{i}"),
                    paths: vec!["drivers/irqchip/".to_string()],
                    symbols: Vec::new(),
                    anchors: vec!["COMMON_ANCHOR_TOK".to_string()],
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "COMMON_ANCHOR_TOK repeated.".to_string(),
                    doc_source: String::new(),
                    is_builtin_note: false,
                });
            }
            out
        };

        for (repo, rev) in [(&work, "HEAD"), (&bare, "HEAD"), (&work, ":/initial")] {
            let mut chunks = make_chunks();
            build_code_bridge(
                &mut chunks,
                Some(repo),
                rev,
                std::slice::from_ref(&extra_dir),
            )
            .await
            .unwrap();

            assert_eq!(
                chunks[0].bridged_files,
                vec!["drivers/irqchip/irq-gic-v3-its.c"]
            );
            assert_eq!(chunks[0].bridged_symbols, vec!["irq_gic_v3_configure_reg"]);
            // Struct table header must NOT inherit stale irq_gic_v3_configure_reg.
            assert_eq!(
                chunks[1].bridged_files,
                vec!["drivers/irqchip/irq-gic-v3-its.c"]
            );
            assert!(chunks[1].bridged_symbols.is_empty());
            // Trailing-slash glob `arch/*/crypto/` bridges arch/arm64/crypto/aes.c.
            assert_eq!(chunks[2].bridged_files, vec!["arch/arm64/crypto/aes.c"]);
            assert_eq!(chunks[2].bridged_symbols, vec!["arm64_aes_init"]);
            // Unrelated subsystem bridges only drivers/other/other.c plus non-hidden extra header.
            assert_eq!(
                chunks[3].bridged_files,
                vec!["drivers/other/other.c", "vendor_regs.h"]
            );
            assert_eq!(chunks[3].bridged_symbols, vec!["other_fn"]);
            for ch in &chunks[4..] {
                assert!(ch.bridged_files.is_empty());
                assert!(ch.bridged_symbols.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn test_run_build_end_to_end_roundtrip_and_error_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let docs_dir = tmp.path().join("docs");
        std::fs::create_dir_all(docs_dir.join("sub_a")).unwrap();
        std::fs::create_dir_all(docs_dir.join("sub_b")).unwrap();
        std::fs::write(
            docs_dir.join("sub_a/regs.txt"),
            "1.1 Control\nREG_ALPHA_CTL enables TX queue.\n",
        )
        .unwrap();
        std::fs::write(
            docs_dir.join("sub_b/regs.txt"),
            "1.1 Control\nREG_ALPHA_CTL enables TX queue.\n",
        )
        .unwrap();
        std::fs::write(docs_dir.join(".hidden.txt"), "HIDDEN_SECRET_TOK\n").unwrap();

        let single_md = tmp.path().join("guide.md");
        std::fs::write(
            &single_md,
            "+++\ntitle = \"Guide\"\npaths = [\"drivers/demo/\"]\n+++\n## Reset\nClear `REG_BETA_RST` first.\n",
        )
        .unwrap();

        let output_json = tmp.path().join("out/specs_corpus.json");
        let summary = run_build(
            &[],
            &[format!("Demo:drivers/demo/:{}", docs_dir.display())],
            &[format!("Guide:drivers/demo/:{}", single_md.display())],
            None,
            "HEAD",
            &[],
            &output_json,
        )
        .await
        .unwrap();
        assert_eq!(summary.chunks, 3);
        assert!(output_json.is_file());

        // Round-trip load the generated JSON corpus directly in IndexedSpecCorpus.
        let src = ExternalDocSource {
            name: "demo_corpus".to_string(),
            path: output_json.to_string_lossy().into_owned(),
            stages: vec!["hardware".to_string()],
            prompt_hint: None,
            paths: Vec::new(),
        };
        let corpus = IndexedSpecCorpus::load_sources(&[src], None).unwrap();
        assert_eq!(corpus.chunks.len(), 3);
        assert!(
            !corpus
                .chunks
                .iter()
                .any(|c| c.body.contains("HIDDEN_SECRET_TOK"))
        );
        let hits = corpus.hybrid_search("REG_BETA_RST", None, 2);
        assert!(!hits.is_empty());
        assert!(corpus.chunks[hits[0].1].body.contains("REG_BETA_RST"));

        // Missing inputs and invalid --rev values return clear errors without writing output.
        let bad_out = tmp.path().join("should_not_exist.json");
        assert!(
            run_build(&[], &[], &[], None, "HEAD", &[], &bad_out)
                .await
                .is_err()
        );
        assert!(
            run_build(
                &[],
                &[format!(
                    "Demo:drivers/:{}",
                    tmp.path().join("missing").display()
                )],
                &[],
                None,
                "HEAD",
                &[],
                &bad_out,
            )
            .await
            .is_err()
        );
        for bad_rev in ["", "   ", "--all", "HEAD\0bad"] {
            assert!(
                validate_git_rev(bad_rev).is_err(),
                "expected invalid rev error for {bad_rev:?}"
            );
            assert!(
                run_build(
                    &[],
                    &[format!("Demo:drivers/demo/:{}", docs_dir.display())],
                    &[],
                    Some(&docs_dir),
                    bad_rev,
                    &[],
                    &bad_out,
                )
                .await
                .is_err(),
                "expected run_build rejection for rev {bad_rev:?}"
            );
        }
        assert!(!bad_out.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_bounded_pdftotext_enforces_size_cap_and_timeout() {
        let label = Path::new("spec.pdf");

        let mut ok_cmd = tokio::process::Command::new("/bin/sh");
        ok_cmd.args(["-c", "printf 'REG_CTRL 0x10\\n'"]);
        let text = run_bounded_pdftotext(&mut ok_cmd, label, 64, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(text, "REG_CTRL 0x10\n");

        let mut huge_cmd = tokio::process::Command::new("/bin/sh");
        huge_cmd.args(["-c", "printf '0123456789abcdef0123456789abcdef\\n'"]);
        let cap_err =
            run_bounded_pdftotext(&mut huge_cmd, label, 16, std::time::Duration::from_secs(5))
                .await
                .unwrap_err();
        assert!(
            cap_err.to_string().contains("exceeded 16 byte limit"),
            "unexpected cap error: {cap_err:#}"
        );

        let mut slow_cmd = tokio::process::Command::new("/bin/sh");
        slow_cmd.args(["-c", "sleep 5"]);
        let timeout_err = run_bounded_pdftotext(
            &mut slow_cmd,
            label,
            64,
            std::time::Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(
            timeout_err.to_string().contains("timed out"),
            "unexpected timeout error: {timeout_err:#}"
        );

        let mut missing_cmd = tokio::process::Command::new("/nonexistent/pdftotext-missing");
        let missing_err = run_bounded_pdftotext(
            &mut missing_cmd,
            label,
            64,
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        let chain = format!("{missing_err:#}");
        assert!(chain.contains("pdftotext"), "missing program in: {chain}");
        assert!(
            !chain.contains("spawn git"),
            "misleading git mention: {chain}"
        );
    }

    #[test]
    fn test_write_json_atomic_rejects_oversized_corpus_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("corpus.json");
        std::fs::write(&out, b"existing\n").unwrap();
        let chunk = SpecChunkRecord {
            chunk_id: "c1".to_string(),
            subsystem: "Sub".to_string(),
            source_file: "spec.md".to_string(),
            section_title: "Title".to_string(),
            page_range: "p.1".to_string(),
            paths: Vec::new(),
            symbols: Vec::new(),
            anchors: Vec::new(),
            bridged_files: Vec::new(),
            bridged_symbols: Vec::new(),
            tokens: 10,
            body: "x".repeat(256),
            doc_source: String::new(),
            is_builtin_note: false,
        };
        let err = write_json_atomic_with_limit(&out, &[chunk], 64).unwrap_err();
        assert!(
            err.to_string()
                .contains("exceeding the 64 byte loader limit"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "existing\n");
    }

    #[cfg(unix)]
    #[test]
    fn test_index_dir_blocking_propagates_unreadable_dir_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.md"), "## H\nbody\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Skip cleanly if the test process bypasses Unix mode 000 (e.g. root).
        let unreadable = std::fs::read_dir(&locked).is_err();
        let res = if unreadable {
            Some(index_dir_blocking(&ParsedSpecArg {
                path: locked.clone(),
                subsystem: "Sub".to_string(),
                paths: Vec::new(),
            }))
        } else {
            None
        };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        if let Some(res) = res {
            let err = res.unwrap_err();
            assert!(
                err.to_string()
                    .contains("failed to read documentation directory"),
                "unexpected error: {err:#}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_scan_extra_source_dirs_propagates_unreadable_file_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let src_file = dir.path().join("regs.h");
        std::fs::write(&src_file, "#define REG_FOO 0x10\n").unwrap();
        std::fs::set_permissions(&src_file, std::fs::Permissions::from_mode(0o000)).unwrap();

        let unreadable = std::fs::read(&src_file).is_err();
        let res = if unreadable {
            Some(scan_extra_source_dirs_blocking(
                &[dir.path().to_path_buf()],
                &["REG_FOO".to_string()],
            ))
        } else {
            None
        };
        std::fs::set_permissions(&src_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        if let Some(res) = res {
            let err = res.unwrap_err();
            assert!(
                err.to_string().contains("cannot read extra source file"),
                "unexpected error: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn test_build_code_bridge_col0_matches_and_empty_pathspec_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(work.join("drivers/demo")).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["config", "grep.lineNumber", "true"],
            vec!["config", "grep.column", "true"],
        ] {
            let out = git_cmd::in_dir_async(&work)
                .args(&args)
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        }
        std::fs::write(
            work.join("drivers/demo/dev.c"),
            concat!(
                "int first_func(void)\n",
                "{\n",
                "    return REG_ALPHA_VAL;\n",
                "}\n",
                "static const u32 REG_TOPLEVEL_VAL = GENMASK(7, 0);\n",
                "static const u32 multiline_mask = GENMASK(\n",
                "    REG_MULTILINE_ARG, 0);\n",
                "int second_func(u32 REG_PARAM_VAL)\n",
                "{\n",
                "#if defined(REG_PREPROC_VAL)\n",
                "    return REG_SECOND_BODY;\n",
                "#endif\n",
                "}\n",
            ),
        )
        .unwrap();
        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "init"]] {
            let out = git_cmd::in_dir_async(&work)
                .args(&args)
                .output()
                .await
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        }

        let make_chunk = |id: &str, anchor: &str, paths: Vec<String>| SpecChunkRecord {
            chunk_id: id.to_string(),
            subsystem: "Demo".to_string(),
            source_file: "demo.md".to_string(),
            section_title: id.to_string(),
            page_range: "p.1".to_string(),
            paths,
            symbols: Vec::new(),
            anchors: vec![anchor.to_string()],
            bridged_files: Vec::new(),
            bridged_symbols: Vec::new(),
            tokens: 10,
            body: anchor.to_string(),
            doc_source: String::new(),
            is_builtin_note: false,
        };

        let mut chunks = vec![
            make_chunk("a", "REG_ALPHA_VAL", vec!["drivers/demo/".to_string()]),
            make_chunk("b", "REG_TOPLEVEL_VAL", vec!["drivers/demo/".to_string()]),
            make_chunk("c", "REG_PARAM_VAL", vec!["drivers/demo/".to_string()]),
            make_chunk("d", "REG_SECOND_BODY", vec!["drivers/demo/".to_string()]),
            make_chunk("p", "REG_PREPROC_VAL", vec!["drivers/demo/".to_string()]),
            make_chunk("m", "REG_MULTILINE_ARG", vec!["drivers/demo/".to_string()]),
        ];
        build_code_bridge(&mut chunks, Some(&work), "HEAD", &[])
            .await
            .unwrap();

        assert_eq!(chunks[0].bridged_symbols, vec!["first_func"]);
        // Column-0 top-level initializer must clear prior `first_func` and not capture `GENMASK`.
        assert!(
            chunks[1].bridged_symbols.is_empty(),
            "unexpected stale symbols for top-level declaration: {:?}",
            chunks[1].bridged_symbols
        );
        // Column-0 function definition updates function tracking for itself, preprocessor
        // lines inside its body, and subsequent body lines (even with grep.column=true).
        assert_eq!(chunks[2].bridged_symbols, vec!["second_func"]);
        assert_eq!(chunks[3].bridged_symbols, vec!["second_func"]);
        assert_eq!(chunks[4].bridged_symbols, vec!["second_func"]);
        // Multiline macro initializer emitted as `git grep -p` `=` header must not capture `GENMASK`.
        assert!(
            chunks[5].bridged_symbols.is_empty(),
            "unexpected macro symbol captured from '=' hunk header: {:?}",
            chunks[5].bridged_symbols
        );

        // Empty/wildcard pathspecs with --repo still validate repo and --rev.
        let mut no_pathspec_chunks = vec![make_chunk("e", "REG_ALPHA_VAL", vec!["*".to_string()])];
        assert!(
            build_code_bridge(&mut no_pathspec_chunks, Some(&work), "HEAD", &[])
                .await
                .is_ok()
        );
        assert!(no_pathspec_chunks[0].bridged_files.is_empty());

        let bad_rev_err = build_code_bridge(
            &mut no_pathspec_chunks,
            Some(&work),
            "nonexistent-rev-xyz",
            &[],
        )
        .await
        .unwrap_err();
        assert!(
            bad_rev_err.to_string().contains("cannot resolve --rev"),
            "unexpected error: {bad_rev_err:#}"
        );

        let non_git = tmp.path().join("not_a_repo");
        std::fs::create_dir_all(&non_git).unwrap();
        let in_enclosing_git = git_cmd::in_dir_async(&non_git)
            .args(["rev-parse", "--git-dir"])
            .output()
            .await
            .is_ok_and(|o| o.status.success());
        if !in_enclosing_git {
            let non_git_err =
                build_code_bridge(&mut no_pathspec_chunks, Some(&non_git), "HEAD", &[])
                    .await
                    .unwrap_err();
            assert!(
                non_git_err.to_string().contains("cannot resolve --rev"),
                "unexpected error: {non_git_err:#}"
            );
        }
        // An uninitialized/empty `.git` directory always fails even if TMPDIR is inside a git repo.
        let broken_repo = tmp.path().join("broken_repo");
        std::fs::create_dir_all(broken_repo.join(".git")).unwrap();
        assert!(
            build_code_bridge(&mut no_pathspec_chunks, Some(&broken_repo), "HEAD", &[])
                .await
                .is_err()
        );
    }

    #[test]
    fn test_docs_build_cli_parses_short_and_long_repo_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: DocsCommand,
        }

        for flag in ["-r", "--repo"] {
            let parsed = TestCli::parse_from([
                "docs",
                "build",
                "--file",
                "Demo:drivers/:/tmp/spec.md",
                flag,
                "/srv/repo",
                "--rev",
                "v6.12",
                "-o",
                "/tmp/out.json",
            ]);
            match parsed.cmd {
                DocsCommand::Build {
                    repo, rev, output, ..
                } => {
                    assert_eq!(repo.as_deref(), Some(Path::new("/srv/repo")));
                    assert_eq!(rev, "v6.12");
                    assert_eq!(output, Path::new("/tmp/out.json"));
                }
            }
        }
    }
}
