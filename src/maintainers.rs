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

//! Linux kernel MAINTAINERS file parsing and subsystem identification.
//!
//! Directly inspired by `scripts/get_maintainer.pl` from the Linux kernel source,
//! this module parses the MAINTAINERS file and matches modified file paths
//! against section inclusion (`F:`), exclusion (`X:`), and regex (`N:`) patterns.

use anyhow::{Context, Result};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::{Arc, RwLock};
use tracing::{error, info};

use crate::bugs_access::{
    self, AccessLevel, RESERVED_SECTION_PREFIX, RawAccessGrant, anonymous_rule_key,
    normalize_section_title,
};
use crate::db::AttributedSubsystem;
use crate::project::ProjectId;

/// Represents a compiled file or directory pattern from an `F:` or `X:` line.
#[derive(Debug, Clone)]
pub enum CompiledPattern {
    /// Trailing slash `dir/`: matches all files in and below `dir/`.
    PrefixDir { prefix: String, depth: usize },
    /// Directory single level `dir/*`: matches all files directly in `dir/`, not subdirectories.
    DirSingleLevel { dir_prefix: String, depth: usize },
    /// Exact file path match `dir/file.c`.
    ExactFile { path: String, depth: usize },
    /// General glob pattern converted to regex (e.g. `*/net/*` or `arch/*/include/*`).
    /// `anchor` is the literal directory prefix before the first wildcard
    /// (`arch/` for `arch/*/include/*`, empty for `*/net/*`); every matching
    /// path starts with it.
    Glob {
        regex: Regex,
        depth: usize,
        anchor: String,
    },
}

impl CompiledPattern {
    /// Compiles a pattern string from an `F:` or `X:` line into a `CompiledPattern`.
    pub fn compile(raw_pattern: &str) -> Self {
        let pattern = raw_pattern.trim().trim_start_matches("./");
        let depth = pattern.matches('/').count();
        let is_wildcard = |s: &str| s.contains(['*', '?']);

        // The literal shortcuts below compare the directory part verbatim, so
        // they only apply when it has no wildcard. "arch/*/boot/dts/" and
        // "arch/*/net/*" must reach the glob branch, or they would only match
        // a directory literally named "*".
        if let Some(dir_prefix) = pattern.strip_suffix('*')
            && dir_prefix.ends_with('/')
            && !is_wildcard(dir_prefix)
        {
            CompiledPattern::DirSingleLevel {
                dir_prefix: dir_prefix.to_string(),
                depth,
            }
        } else if pattern.ends_with('/') && !is_wildcard(pattern) {
            CompiledPattern::PrefixDir {
                prefix: pattern.to_string(),
                depth,
            }
        } else if !is_wildcard(pattern) {
            CompiledPattern::ExactFile {
                path: pattern.to_string(),
                depth,
            }
        } else {
            // A trailing slash covers the whole subtree, as it does for the
            // literal PrefixDir case.
            let re_str = if pattern.ends_with('/') {
                glob_to_regex(&format!("{pattern}**"))
            } else {
                glob_to_regex(pattern)
            };
            let regex = Regex::new(&re_str).unwrap_or_else(|_| Regex::new("a^").unwrap());
            let literal_end = pattern.find(['*', '?']).unwrap_or(pattern.len());
            let anchor_end = pattern[..literal_end].rfind('/').map_or(0, |i| i + 1);
            CompiledPattern::Glob {
                regex,
                depth,
                anchor: pattern[..anchor_end].to_string(),
            }
        }
    }

    /// Tests if a file path matches this compiled pattern.
    pub fn is_match(&self, file_path: &str) -> bool {
        let path = file_path.trim_start_matches("./");
        match self {
            CompiledPattern::PrefixDir { prefix, .. } => path.starts_with(prefix),
            CompiledPattern::DirSingleLevel { dir_prefix, .. } => {
                if let Some(rest) = path.strip_prefix(dir_prefix) {
                    !rest.contains('/') && !rest.is_empty()
                } else {
                    false
                }
            }
            CompiledPattern::ExactFile {
                path: expected_path,
                ..
            } => path == expected_path,
            CompiledPattern::Glob { regex, .. } => regex.is_match(path),
        }
    }

    /// Returns the directory depth/specificity of the pattern.
    pub fn depth(&self) -> usize {
        match self {
            CompiledPattern::PrefixDir { depth, .. } => *depth,
            CompiledPattern::DirSingleLevel { depth, .. } => *depth,
            CompiledPattern::ExactFile { depth, .. } => *depth + 1,
            CompiledPattern::Glob { depth, .. } => *depth,
        }
    }

    /// Stable string representation for reconciliation fingerprinting.
    fn fingerprint_key(&self) -> String {
        match self {
            CompiledPattern::PrefixDir { prefix, .. } => format!("P:{prefix}"),
            CompiledPattern::DirSingleLevel { dir_prefix, .. } => format!("D:{dir_prefix}"),
            CompiledPattern::ExactFile { path, .. } => format!("E:{path}"),
            CompiledPattern::Glob { regex, .. } => format!("G:{}", regex.as_str()),
        }
    }
}

fn glob_to_regex(glob: &str) -> String {
    let mut re = String::from("^");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    re.push_str(".*");
                } else {
                    re.push_str("[^/]*");
                }
            }
            '?' => re.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '[' | ']' | '{' | '}' | '\\' => {
                re.push('\\');
                re.push(c);
            }
            _ => re.push(c),
        }
    }
    re.push('$');
    re
}

/// A parsed section from the Linux kernel MAINTAINERS file.
#[derive(Debug, Clone)]
pub struct MaintainerSection {
    /// The section title / subsystem name (e.g. `NETWORKING DRIVERS`, `BTRFS FILE SYSTEM`).
    pub name: String,
    /// `F:` file inclusion patterns.
    pub files: Vec<CompiledPattern>,
    /// `X:` file exclusion patterns.
    pub excludes: Vec<CompiledPattern>,
    /// `N:` regex patterns.
    pub regexes: Vec<Regex>,
    /// `L:` mailing lists.
    pub mailing_lists: Vec<String>,
    /// `M:` / `R:` maintainers and reviewers combined.
    pub maintainers: Vec<String>,
    /// `M:` subsystem maintainers only.
    pub m_maintainers: Vec<String>,
    /// `R:` designated subsystem reviewers only.
    pub r_reviewers: Vec<String>,
    /// `T:` SCM source trees.
    pub trees: Vec<(String, Option<String>)>,
    /// Whether a file pattern claims the whole tree, which in the current file
    /// means `F: *` or `F: */` and only occurs in THE REST.
    ///
    /// This cannot be recovered from the compiled patterns: `*` compiles to a
    /// glob that matches only top-level files, and `*/` is not compiled at
    /// all. Both are plainly meant as "everything", so the intent is recorded
    /// while the raw text is still in hand.
    pub catch_all: bool,
}

/// Extracts the address from a MAINTAINERS entry such as
/// `Linus Torvalds <torvalds@linux-foundation.org>`.
///
/// Entries are conventionally a display name followed by an address in angle
/// brackets, but a bare address also occurs, so the brackets are optional. The
/// result is lowercased because the addresses are later compared against an
/// address a person typed into a sign-in form.
///
/// Anything that does not look like an address yields None rather than a
/// best-effort string: an entry that cannot be parsed must not become a
/// principal that some other entry could collide with.
pub fn maintainer_address(entry: &str) -> Option<String> {
    let candidate = match (entry.find('<'), entry.rfind('>')) {
        (Some(open), Some(close)) if close > open + 1 => &entry[open + 1..close],
        _ => entry,
    };
    let address = candidate
        .trim()
        .trim_matches('"')
        .trim()
        .to_ascii_lowercase();
    let (local, domain) = address.split_once('@')?;
    let looks_like_an_address = !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !address.contains(char::is_whitespace)
        && address.matches('@').count() == 1;
    looks_like_an_address.then_some(address)
}

impl MaintainerSection {
    /// The addresses of everyone listed on an `M:` or `R:` line.
    ///
    /// Reviewers are deliberately not distinguished from maintainers: both are
    /// people the kernel already trusts with the subsystem.
    pub fn maintainer_addresses(&self) -> impl Iterator<Item = String> + '_ {
        self.maintainers
            .iter()
            .filter_map(|m| maintainer_address(m))
    }

    /// The addresses listed specifically on `M:` lines.
    pub fn m_maintainer_addresses(&self) -> impl Iterator<Item = String> + '_ {
        self.m_maintainers
            .iter()
            .filter_map(|m| maintainer_address(m))
    }

    /// The addresses listed specifically on `R:` lines.
    pub fn r_reviewer_addresses(&self) -> impl Iterator<Item = String> + '_ {
        self.r_reviewers
            .iter()
            .filter_map(|r| maintainer_address(r))
    }

    /// Checks if a file path matches this section.
    /// Returns `Some(depth)` with the matched pattern depth if matched, or `None` if not matched or excluded.
    pub fn match_file(&self, file_path: &str) -> Option<usize> {
        let normalized = file_path.trim_start_matches("./");

        // 1. Check exclusions (X: lines take precedence)
        for exclude in &self.excludes {
            if exclude.is_match(normalized) {
                return None;
            }
        }

        // 2. Check inclusions (F: lines)
        let mut best_depth: Option<usize> = None;
        for pattern in &self.files {
            if pattern.is_match(normalized) {
                let d = pattern.depth();
                best_depth = Some(best_depth.map_or(d, |curr: usize| curr.max(d)));
            }
        }

        // 3. Check regexes (N: lines)
        if best_depth.is_none() {
            for re in &self.regexes {
                if re.is_match(normalized) {
                    best_depth = Some(0);
                    break;
                }
            }
        }

        best_depth
    }
}

/// `(section index, pattern depth)` pairs sharing one lookup key.
type SectionHits = Vec<(usize, usize)>;

/// Answers [`MaintainersIndex::match_file`] for many paths at once.
///
/// `match_file` tests every pattern of every section, which is fine for the
/// handful of files in a patch but takes minutes for a whole kernel tree
/// (some 90,000 files against roughly 10,000 `F:` patterns). This matcher
/// buckets patterns by the directory they are anchored to, so a file is only
/// compared with patterns anchored at one of its ancestor directories. Its
/// results are identical to `match_file`.
#[derive(Debug)]
struct FileMatcherBuckets {
    exact: HashMap<String, SectionHits>,
    prefix_dirs: HashMap<String, SectionHits>,
    single_level: HashMap<String, SectionHits>,
    globs: HashMap<String, Vec<(usize, Regex, usize)>>,
    with_regexes: Vec<usize>,
}

impl FileMatcherBuckets {
    fn new(sections: &[MaintainerSection]) -> Self {
        let mut buckets = Self {
            exact: HashMap::new(),
            prefix_dirs: HashMap::new(),
            single_level: HashMap::new(),
            globs: HashMap::new(),
            with_regexes: Vec::new(),
        };
        for (idx, section) in sections.iter().enumerate() {
            if !section.regexes.is_empty() {
                buckets.with_regexes.push(idx);
            }
            for pattern in &section.files {
                let depth = pattern.depth();
                match pattern {
                    CompiledPattern::ExactFile { path, .. } => {
                        buckets
                            .exact
                            .entry(path.clone())
                            .or_default()
                            .push((idx, depth));
                    }
                    CompiledPattern::PrefixDir { prefix, .. } => {
                        buckets
                            .prefix_dirs
                            .entry(prefix.clone())
                            .or_default()
                            .push((idx, depth));
                    }
                    CompiledPattern::DirSingleLevel { dir_prefix, .. } => {
                        buckets
                            .single_level
                            .entry(dir_prefix.clone())
                            .or_default()
                            .push((idx, depth));
                    }
                    CompiledPattern::Glob { regex, anchor, .. } => {
                        buckets.globs.entry(anchor.clone()).or_default().push((
                            idx,
                            regex.clone(),
                            depth,
                        ));
                    }
                }
            }
        }
        buckets
    }

    fn match_file(&self, sections: &[MaintainerSection], file_path: &str) -> Vec<String> {
        let path = file_path.trim_start_matches("./");
        let mut best: HashMap<usize, usize> = HashMap::new();
        let mut record = |idx: usize, depth: usize| {
            best.entry(idx)
                .and_modify(|d| *d = (*d).max(depth))
                .or_insert(depth);
        };

        for &(idx, depth) in self.exact.get(path).into_iter().flatten() {
            record(idx, depth);
        }
        let parent_end = path.rfind('/').map_or(0, |i| i + 1);
        for &(idx, depth) in self
            .single_level
            .get(&path[..parent_end])
            .into_iter()
            .flatten()
        {
            record(idx, depth);
        }
        // Every ancestor directory prefix ("a/", "a/b/", ...), plus the
        // empty anchor of globs that start with a wildcard.
        let ancestors = std::iter::once(0)
            .chain(path.match_indices('/').map(|(i, _)| i + 1))
            .map(|end| &path[..end]);
        for prefix in ancestors {
            for &(idx, depth) in self.prefix_dirs.get(prefix).into_iter().flatten() {
                record(idx, depth);
            }
            for (idx, regex, depth) in self.globs.get(prefix).into_iter().flatten() {
                if regex.is_match(path) {
                    record(*idx, *depth);
                }
            }
        }

        let excluded = |idx: usize| sections[idx].excludes.iter().any(|x| x.is_match(path));
        best.retain(|idx, _| !excluded(*idx));
        for &idx in &self.with_regexes {
            if !best.contains_key(&idx)
                && !excluded(idx)
                && sections[idx].regexes.iter().any(|re| re.is_match(path))
            {
                best.insert(idx, 0);
            }
        }

        let mut matches: Vec<(&MaintainerSection, usize)> = best
            .into_iter()
            .map(|(idx, depth)| (&sections[idx], depth))
            .collect();
        matches.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));
        matches
            .into_iter()
            .map(|(sec, _)| sec.name.clone())
            .collect()
    }

    fn match_files<I, S>(&self, sections: &[MaintainerSection], file_paths: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut matched_names = Vec::new();
        let mut seen = HashSet::new();
        for file_path in file_paths {
            for sub in self.match_file(sections, file_path.as_ref()) {
                if seen.insert(sub.clone()) {
                    matched_names.push(sub);
                }
            }
        }
        matched_names
    }
}

pub struct FileMatcher<'a> {
    sections: &'a [MaintainerSection],
    buckets: FileMatcherBuckets,
}

impl<'a> FileMatcher<'a> {
    fn new(sections: &'a [MaintainerSection]) -> Self {
        Self {
            sections,
            buckets: FileMatcherBuckets::new(sections),
        }
    }

    /// Matched section names for `file_path`, most specific first, exactly
    /// as [`MaintainersIndex::match_file`] returns them.
    pub fn match_file(&self, file_path: &str) -> Vec<String> {
        self.buckets.match_file(self.sections, file_path)
    }

    /// Deduplicated union of [`Self::match_file`] across `file_paths`.
    pub fn match_files<I, S>(&self, file_paths: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.buckets.match_files(self.sections, file_paths)
    }
}

/// Owned counterpart to [`FileMatcher`] backed by `Arc<MaintainersIndex>`,
/// suitable for sharing across `tokio::task::spawn_blocking` pages without
/// rebuilding pattern buckets.
#[derive(Debug)]
pub struct OwnedFileMatcher {
    index: Arc<MaintainersIndex>,
    buckets: FileMatcherBuckets,
}

impl OwnedFileMatcher {
    fn new(index: Arc<MaintainersIndex>) -> Self {
        let buckets = FileMatcherBuckets::new(&index.sections);
        Self { index, buckets }
    }

    /// Matched section names for `file_path`, most specific first, exactly
    /// as [`MaintainersIndex::match_file`] returns them.
    pub fn match_file(&self, file_path: &str) -> Vec<String> {
        self.buckets.match_file(&self.index.sections, file_path)
    }

    /// Deduplicated union of [`Self::match_file`] across `file_paths`.
    pub fn match_files<I, S>(&self, file_paths: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.buckets.match_files(&self.index.sections, file_paths)
    }
}

#[derive(Debug, Clone)]
enum AccessPathRule {
    /// Standalone, extended, or replaced pattern list: matches when no
    /// `excludes` match and at least one `paths` pattern matches.
    Patterns {
        auth_key: String,
        raw_paths: Vec<String>,
        raw_excludes: Vec<String>,
        paths: Vec<CompiledPattern>,
        excludes: Vec<CompiledPattern>,
    },
    /// Path-narrowed existing `MAINTAINERS` section (`replace_paths == false`
    /// with non-empty `exclude_paths`).
    InheritedWithOverrides {
        auth_key: String,
        section_indices: Vec<usize>,
        raw_extra_paths: Vec<String>,
        raw_excludes: Vec<String>,
        extra_paths: Vec<CompiledPattern>,
        excludes: Vec<CompiledPattern>,
    },
}

impl AccessPathRule {
    fn patterns(auth_key: String, raw_paths: Vec<String>, raw_excludes: Vec<String>) -> Self {
        let paths = raw_paths
            .iter()
            .map(|p| CompiledPattern::compile(p))
            .collect();
        let excludes = raw_excludes
            .iter()
            .map(|x| CompiledPattern::compile(x))
            .collect();
        Self::Patterns {
            auth_key,
            raw_paths,
            raw_excludes,
            paths,
            excludes,
        }
    }

    fn inherited_with_overrides(
        auth_key: String,
        section_indices: Vec<usize>,
        raw_extra_paths: Vec<String>,
        raw_excludes: Vec<String>,
    ) -> Self {
        let extra_paths = raw_extra_paths
            .iter()
            .map(|p| CompiledPattern::compile(p))
            .collect();
        let excludes = raw_excludes
            .iter()
            .map(|x| CompiledPattern::compile(x))
            .collect();
        Self::InheritedWithOverrides {
            auth_key,
            section_indices,
            raw_extra_paths,
            raw_excludes,
            extra_paths,
            excludes,
        }
    }

    fn auth_key(&self) -> &str {
        match self {
            Self::Patterns { auth_key, .. } | Self::InheritedWithOverrides { auth_key, .. } => {
                auth_key
            }
        }
    }

    fn covers(&self, sections: &[MaintainerSection], file_path: &str) -> bool {
        match self {
            Self::Patterns {
                paths, excludes, ..
            } => {
                !excludes.iter().any(|x| x.is_match(file_path))
                    && paths.iter().any(|p| p.is_match(file_path))
            }
            Self::InheritedWithOverrides {
                section_indices,
                extra_paths,
                excludes,
                ..
            } => {
                if excludes.iter().any(|x| x.is_match(file_path)) {
                    return false;
                }
                section_indices
                    .iter()
                    .any(|&idx| sections[idx].match_file(file_path).is_some())
                    || extra_paths.iter().any(|p| p.is_match(file_path))
            }
        }
    }

    fn fingerprint_entry(&self, sections: &[MaintainerSection]) -> (String, Vec<String>) {
        match self {
            Self::Patterns {
                auth_key,
                raw_paths,
                raw_excludes,
                ..
            } => {
                let mut items: Vec<String> =
                    raw_paths.iter().map(|p| p.trim().to_string()).collect();
                items.extend(
                    raw_excludes
                        .iter()
                        .map(|x| format!("\0exclude:{}", x.trim())),
                );
                items.sort();
                items.dedup();
                (auth_key.clone(), items)
            }
            Self::InheritedWithOverrides {
                auth_key,
                section_indices,
                raw_extra_paths,
                raw_excludes,
                ..
            } => {
                let mut items: Vec<String> = raw_extra_paths
                    .iter()
                    .map(|p| p.trim().to_string())
                    .collect();
                items.extend(
                    raw_excludes
                        .iter()
                        .map(|x| format!("\0exclude:{}", x.trim())),
                );
                for &idx in section_indices {
                    let sec = &sections[idx];
                    items.extend(
                        sec.files
                            .iter()
                            .map(|f| format!("\0inherit_f:{}", f.fingerprint_key())),
                    );
                    items.extend(
                        sec.excludes
                            .iter()
                            .map(|x| format!("\0inherit_x:{}", x.fingerprint_key())),
                    );
                    items.extend(
                        sec.regexes
                            .iter()
                            .map(|n| format!("\0inherit_n:{}", n.as_str())),
                    );
                }
                items.sort();
                items.dedup();
                (auth_key.clone(), items)
            }
        }
    }
}

#[derive(Default)]
struct FoldedSectionGrant {
    emails: BTreeMap<String, AccessLevel>,
    replaced_paths: bool,
    read_write_paths: Vec<String>,
    read_only_paths: Vec<String>,
    exclude_paths: Vec<String>,
}

impl FoldedSectionGrant {
    fn apply(&mut self, grant: &RawAccessGrant) {
        if grant.replace_emails {
            self.emails.clear();
        }
        for raw in &grant.exclude_emails {
            if let Some(addr) = maintainer_address(raw) {
                self.emails.remove(&addr);
            }
        }
        for raw in &grant.read {
            if let Some(addr) = maintainer_address(raw) {
                self.emails
                    .entry(addr)
                    .and_modify(|cur| *cur = (*cur).max(AccessLevel::Read))
                    .or_insert(AccessLevel::Read);
            }
        }
        for raw in &grant.read_write {
            if let Some(addr) = maintainer_address(raw) {
                self.emails.insert(addr, AccessLevel::ReadWrite);
            }
        }
        let path_level = grant.access.unwrap_or(AccessLevel::ReadWrite);
        if grant.replace_paths {
            self.replaced_paths = true;
            self.read_write_paths.clear();
            self.read_only_paths.clear();
            self.exclude_paths.clone_from(&grant.exclude_paths);
        } else {
            self.exclude_paths
                .extend(grant.exclude_paths.iter().cloned());
        }
        match path_level {
            AccessLevel::ReadWrite => self.read_write_paths.extend(grant.paths.iter().cloned()),
            AccessLevel::Read => self.read_only_paths.extend(grant.paths.iter().cloned()),
        }
    }
}

/// In-memory index of all parsed MAINTAINERS sections and `bugs_access.toml`
/// access-control rules.
#[derive(Debug, Clone, Default)]
pub struct MaintainersIndex {
    sections: Vec<MaintainerSection>,
    /// True when the base index loaded cleanly (either parsed from MAINTAINERS
    /// with at least one section, or constructed via [`Self::without_maintainers`]
    /// for a project without a MAINTAINERS file). False on [`Self::new`] so an
    /// unreadable repository never triggers a destructive reconciliation walk.
    ready_for_reconcile: bool,
    /// Raw MAINTAINERS section titles an address is listed against (`M:` or
    /// `R:`), keyed by lowercased address.
    subsystems_by_address: HashMap<String, BTreeSet<String>>,
    /// Effective access-control standing per lowercased address, mapping each
    /// authorization section key to the strongest [`AccessLevel`] granted.
    access_by_address: HashMap<String, BTreeMap<String, AccessLevel>>,
    /// Addresses listed on a section that claims the whole tree.
    global_addresses: HashSet<String>,
    /// Active path rules (`bugs_access.toml`) that emit rows into
    /// `bug_upstream_sections` and `patchset_upstream_sections`.
    /// [`MaintainersIndex::match_files`] never consults them.
    access_path_rules: Vec<AccessPathRule>,
    /// Git blob OID of the top-of-trunk `MAINTAINERS` file this index was
    /// parsed from, when loaded from git. Used by `GitSyncWorker` to detect
    /// upstream `MAINTAINERS` updates without re-parsing unchanged files.
    source_blob_oid: Option<String>,
}

impl MaintainersIndex {
    /// Creates an unloaded empty index (`!is_ready_for_reconcile()`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an index for a project that has no kernel `MAINTAINERS` file
    /// (`is_ready_for_reconcile() == true`), ready to attach `bugs_access.toml`
    /// grants.
    pub fn without_maintainers() -> Self {
        Self {
            ready_for_reconcile: true,
            ..Self::default()
        }
    }

    /// Loads `MAINTAINERS` (when `project.uses_maintainers()`) and attaches
    /// `projects/<project>/bugs_access.toml`.
    pub fn load_for_project(project: ProjectId, repo_path: &Path) -> Arc<Self> {
        let mut idx = if project.uses_maintainers() {
            match Self::from_top_of_trunk(repo_path) {
                Ok(idx) => {
                    info!(
                        "Successfully parsed and indexed {} MAINTAINERS sections from top-of-trunk of Linus's tree",
                        idx.len()
                    );
                    idx
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to load MAINTAINERS from top-of-trunk: {}. Using empty index.",
                        e
                    );
                    return Arc::new(Self::new());
                }
            }
        } else {
            info!("Project {project} does not use kernel MAINTAINERS; skipping index.");
            Self::without_maintainers()
        };

        match bugs_access::load_for_project(project) {
            Ok((path, grants)) => {
                let listed = grants.len();
                let kept = idx.set_bugs_access(grants);
                if listed > 0 {
                    info!("Loaded {kept} of {listed} bugs_access grants from {path}");
                }
            }
            Err(e) => error!("Ignoring bugs_access grants: {e:#}"),
        }
        Arc::new(idx)
    }

    /// Whether this index has its authoritative base loaded and can safely
    /// reconcile stored grant rows.
    pub fn is_ready_for_reconcile(&self) -> bool {
        self.ready_for_reconcile
    }

    /// Builds the index, including the address lookups derived from it.
    fn from_sections(sections: Vec<MaintainerSection>) -> Self {
        let ready_for_reconcile = !sections.is_empty();
        let mut subsystems_by_address: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut global_addresses = HashSet::new();
        for section in &sections {
            for address in section.maintainer_addresses() {
                if section.catch_all {
                    global_addresses.insert(address.clone());
                }
                subsystems_by_address
                    .entry(address)
                    .or_default()
                    .insert(section.name.clone());
            }
        }
        let mut idx = Self {
            sections,
            ready_for_reconcile,
            subsystems_by_address,
            access_by_address: HashMap::new(),
            global_addresses,
            access_path_rules: Vec::new(),
            source_blob_oid: None,
        };
        idx.reset_access_to_maintainers();
        idx
    }

    fn reset_access_to_maintainers(&mut self) {
        self.access_by_address.clear();
        self.access_path_rules.clear();
        for section in &self.sections {
            if section.catch_all {
                continue;
            }
            for address in section.maintainer_addresses() {
                self.access_by_address
                    .entry(address)
                    .or_default()
                    .insert(section.name.clone(), AccessLevel::ReadWrite);
            }
        }
    }

    fn remove_section_from_access(&mut self, section_key: &str) {
        self.access_by_address.retain(|_, map| {
            map.remove(section_key);
            !map.is_empty()
        });
    }

    fn insert_section_access(&mut self, section_key: &str, emails: &BTreeMap<String, AccessLevel>) {
        for (addr, &level) in emails {
            self.access_by_address
                .entry(addr.clone())
                .or_default()
                .entry(section_key.to_string())
                .and_modify(|cur| *cur = (*cur).max(level))
                .or_insert(level);
        }
    }

    /// Attaches `bugs_access.toml` rules, replacing any attached before, and
    /// returns how many `[[grant]]` entries were kept.
    ///
    /// Invalid or ambiguous entries are dropped with an error logged so a
    /// section rename upstream or a malformed rule fails closed without
    /// preventing daemon startup.
    pub fn set_bugs_access(&mut self, grants: Vec<RawAccessGrant>) -> usize {
        self.reset_access_to_maintainers();
        let mut maint_by_norm: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, sec) in self.sections.iter().enumerate() {
            maint_by_norm
                .entry(normalize_section_title(&sec.name))
                .or_default()
                .push(idx);
        }

        let mut existing_groups: Vec<(String, Vec<RawAccessGrant>)> = Vec::new();
        let mut custom_groups: Vec<(String, String, Vec<RawAccessGrant>)> = Vec::new();
        let mut anon_grants: Vec<RawAccessGrant> = Vec::new();

        for grant in grants {
            if let Err(why) = bugs_access::validate_grant(&grant) {
                error!("Dropping bugs_access grant {:?}: {why}", grant.section);
                continue;
            }
            let Some(raw_title) = grant.section.clone() else {
                anon_grants.push(grant);
                continue;
            };
            let norm = normalize_section_title(&raw_title);
            if let Some(indices) = maint_by_norm.get(&norm) {
                let canonical = &self.sections[indices[0]].name;
                if indices.iter().any(|&i| self.sections[i].catch_all) {
                    error!(
                        "Dropping bugs_access grant for {:?}: it is a catch-all section",
                        canonical
                    );
                    continue;
                }
                if !grant.paths.is_empty()
                    && !grant.replace_paths
                    && grant.has_emails()
                    && !grant.replace_emails
                {
                    error!(
                        "Dropping bugs_access grant for existing MAINTAINERS section {:?}: \
                         setting both `paths` and `read`/`read_write` without `replace_paths` \
                         or `replace_emails` is ambiguous; split into separate `[[grant]]` \
                         entries or use a custom section",
                        canonical
                    );
                    continue;
                }
                if let Some((_, list)) = existing_groups.iter_mut().find(|(k, _)| k == &norm) {
                    list.push(grant);
                } else {
                    existing_groups.push((norm, vec![grant]));
                }
            } else if grant.access.is_some() {
                error!(
                    "Dropping bugs_access grant for {:?}: `access` applies only to existing \
                     MAINTAINERS sections; list addresses under `read` or `read_write` on custom \
                     sections",
                    raw_title
                );
                continue;
            } else if let Some((_, _, list)) = custom_groups.iter_mut().find(|(k, _, _)| k == &norm)
            {
                list.push(grant);
            } else {
                custom_groups.push((norm, raw_title, vec![grant]));
            }
        }

        let mut kept = 0usize;
        for (norm, group) in existing_groups {
            let indices = maint_by_norm[&norm].clone();
            kept += self.apply_existing_section_grants(&indices, &group);
        }
        for (norm, raw_title, group) in custom_groups {
            kept += self.apply_custom_section_grants(&norm, &raw_title, &group);
        }
        for grant in anon_grants {
            self.apply_anonymous_grant(grant);
            kept += 1;
        }
        kept
    }

    fn apply_existing_section_grants(
        &mut self,
        indices: &[usize],
        group: &[RawAccessGrant],
    ) -> usize {
        let canonical = self.sections[indices[0]].name.clone();
        let mut folded = FoldedSectionGrant::default();
        for &idx in indices {
            for addr in self.sections[idx].maintainer_addresses() {
                folded.emails.insert(addr, AccessLevel::ReadWrite);
            }
        }
        for grant in group {
            folded.apply(grant);
        }

        self.remove_section_from_access(&canonical);
        let path_narrowed = folded.replaced_paths || !folded.exclude_paths.is_empty();
        if !path_narrowed {
            self.insert_section_access(&canonical, &folded.emails);
            if !folded.read_write_paths.is_empty() && !folded.emails.is_empty() {
                self.access_path_rules.push(AccessPathRule::patterns(
                    canonical.clone(),
                    folded.read_write_paths,
                    Vec::new(),
                ));
            }
            self.attach_read_only_extra_paths(
                &canonical,
                &folded.emails,
                folded.read_only_paths,
                Vec::new(),
            );
        } else {
            let override_key = format!("{RESERVED_SECTION_PREFIX}override:{canonical}");
            if folded.replaced_paths {
                if !folded.read_write_paths.is_empty() && !folded.emails.is_empty() {
                    self.insert_section_access(&override_key, &folded.emails);
                    self.access_path_rules.push(AccessPathRule::patterns(
                        override_key,
                        folded.read_write_paths,
                        folded.exclude_paths.clone(),
                    ));
                }
            } else {
                self.insert_section_access(&override_key, &folded.emails);
                if !folded.emails.is_empty() {
                    self.access_path_rules
                        .push(AccessPathRule::inherited_with_overrides(
                            override_key,
                            indices.to_vec(),
                            folded.read_write_paths,
                            folded.exclude_paths.clone(),
                        ));
                }
            }
            self.attach_read_only_extra_paths(
                &canonical,
                &folded.emails,
                folded.read_only_paths,
                folded.exclude_paths,
            );
        }
        group.len()
    }

    fn attach_read_only_extra_paths(
        &mut self,
        canonical: &str,
        emails: &BTreeMap<String, AccessLevel>,
        read_only_paths: Vec<String>,
        exclude_paths: Vec<String>,
    ) {
        if read_only_paths.is_empty() || emails.is_empty() {
            return;
        }
        let read_key = format!("{RESERVED_SECTION_PREFIX}path_read:{canonical}");
        let read_emails: BTreeMap<String, AccessLevel> = emails
            .keys()
            .map(|addr| (addr.clone(), AccessLevel::Read))
            .collect();
        self.insert_section_access(&read_key, &read_emails);
        self.access_path_rules.push(AccessPathRule::patterns(
            read_key,
            read_only_paths,
            exclude_paths,
        ));
    }

    fn apply_custom_section_grants(
        &mut self,
        norm: &str,
        raw_title: &str,
        group: &[RawAccessGrant],
    ) -> usize {
        let mut folded = FoldedSectionGrant::default();
        for grant in group {
            folded.apply(grant);
        }
        debug_assert!(folded.read_only_paths.is_empty());
        if folded.read_write_paths.is_empty() || folded.emails.is_empty() {
            error!(
                "Dropping bugs_access grant(s) for {:?}: no MAINTAINERS section has this title, \
                 and a custom section requires `paths` plus `read` or `read_write`",
                raw_title
            );
            return 0;
        }
        let custom_key = format!("{RESERVED_SECTION_PREFIX}custom:{norm}");
        self.insert_section_access(&custom_key, &folded.emails);
        self.access_path_rules.push(AccessPathRule::patterns(
            custom_key,
            folded.read_write_paths,
            folded.exclude_paths,
        ));
        group.len()
    }

    fn apply_anonymous_grant(&mut self, grant: RawAccessGrant) {
        let rule_key = anonymous_rule_key("rule", &grant.paths, &grant.exclude_paths);
        let mut emails = BTreeMap::new();
        for raw in &grant.read {
            if let Some(addr) = maintainer_address(raw) {
                emails.insert(addr, AccessLevel::Read);
            }
        }
        for raw in &grant.read_write {
            if let Some(addr) = maintainer_address(raw) {
                emails.insert(addr, AccessLevel::ReadWrite);
            }
        }
        self.insert_section_access(&rule_key, &emails);
        if !self
            .access_path_rules
            .iter()
            .any(|r| r.auth_key() == rule_key)
        {
            self.access_path_rules.push(AccessPathRule::patterns(
                rule_key,
                grant.paths,
                grant.exclude_paths,
            ));
        }
    }

    /// Authorization section keys from `bugs_access.toml` path rules covering
    /// any of `files`, in rule order and without duplicates.
    pub fn bugs_access_sections<I, S>(&self, files: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let files: Vec<S> = files.into_iter().collect();
        let mut out: Vec<String> = Vec::new();
        for rule in &self.access_path_rules {
            let key = rule.auth_key();
            if out.iter().any(|existing| existing == key) {
                continue;
            }
            if files
                .iter()
                .any(|f| rule.covers(&self.sections, f.as_ref()))
            {
                out.push(key.to_string());
            }
        }
        out
    }

    /// The sections that confer access over changes to `files`: every
    /// MAINTAINERS match, then every `bugs_access.toml` path rule covering the
    /// files.
    pub fn attribute_files<I, S>(&self, files: I) -> Vec<AttributedSubsystem>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let files: Vec<S> = files.into_iter().collect();
        let mut out: Vec<AttributedSubsystem> = self
            .match_files(files.iter().map(AsRef::as_ref))
            .into_iter()
            .map(AttributedSubsystem::from_maintainers)
            .collect();
        out.extend(
            self.bugs_access_sections(files.iter().map(AsRef::as_ref))
                .into_iter()
                .map(AttributedSubsystem::from_upstream_grant),
        );
        out
    }

    /// A stable description of the active `bugs_access.toml` path rules. Stored
    /// database rows derived from path rules are stale whenever this changes;
    /// email-only or access-level edits leave it unchanged.
    pub fn bugs_access_fingerprint(&self) -> String {
        let mut entries: Vec<(String, Vec<String>)> = self
            .access_path_rules
            .iter()
            .map(|r| r.fingerprint_entry(&self.sections))
            .collect();
        entries.sort();
        serde_json::to_string(&entries).unwrap_or_default()
    }

    /// SHA-256 fingerprint of the section-to-file mapping rules parsed from
    /// `MAINTAINERS`.
    ///
    /// Renaming a section or editing its `F:`/`X:`/`N:` rules changes this
    /// fingerprint and triggers `bug_subsystems` reconciliation. Editing only
    /// `M:`/`R:`/`S:`/comment lines leaves it unchanged so an in-memory index
    /// reload incurs zero database writes.
    pub fn maintainers_sections_fingerprint(&self) -> String {
        let mut entries: Vec<_> = self
            .sections
            .iter()
            .map(|sec| {
                let mut files: Vec<String> = sec
                    .files
                    .iter()
                    .map(CompiledPattern::fingerprint_key)
                    .collect();
                files.sort();
                let mut excludes: Vec<String> = sec
                    .excludes
                    .iter()
                    .map(CompiledPattern::fingerprint_key)
                    .collect();
                excludes.sort();
                let mut regexes: Vec<&str> = sec.regexes.iter().map(Regex::as_str).collect();
                regexes.sort();
                (&sec.name, sec.catch_all, files, excludes, regexes)
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));

        let mut hasher = Sha256::new();
        for (name, catch_all, files, excludes, regexes) in entries {
            hasher.update(b"S:");
            hasher.update(name.as_bytes());
            hasher.update(if catch_all { b"\x01" } else { b"\x00" });
            for key in files {
                hasher.update(b"F:");
                hasher.update(key.as_bytes());
                hasher.update(b"\n");
            }
            for key in excludes {
                hasher.update(b"X:");
                hasher.update(key.as_bytes());
                hasher.update(b"\n");
            }
            for re in regexes {
                hasher.update(b"N:");
                hasher.update(re.as_bytes());
                hasher.update(b"\n");
            }
            hasher.update(b"\x1e");
        }
        let digest: [u8; 32] = hasher.finalize().into();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Git blob OID of the `MAINTAINERS` file this index was loaded from, if
    /// loaded via git top-of-trunk.
    pub fn source_blob_oid(&self) -> Option<&str> {
        self.source_blob_oid.as_deref()
    }

    /// Whether any `bugs_access.toml` path rule is active.
    pub fn has_bugs_access_path_rules(&self) -> bool {
        !self.access_path_rules.is_empty()
    }

    /// Raw MAINTAINERS section titles the given address is listed against.
    ///
    /// The address is matched case insensitively, since it arrives from a
    /// sign-in form rather than from the file.
    pub fn subsystems_for_address(&self, address: &str) -> Option<&BTreeSet<String>> {
        self.subsystems_by_address
            .get(&address.trim().to_ascii_lowercase())
    }

    /// Effective authorization sections and [`AccessLevel`]s for `address`,
    /// combining `MAINTAINERS` with `bugs_access.toml` extensions and overrides.
    pub fn section_access_for_address(
        &self,
        address: &str,
    ) -> Option<&BTreeMap<String, AccessLevel>> {
        self.access_by_address
            .get(&address.trim().to_ascii_lowercase())
    }

    /// Whether `address` holds any access standing (catch-all maintainer or at
    /// least one section in `section_access_for_address`).
    pub fn has_access_for_address(&self, address: &str) -> bool {
        self.is_global_maintainer(address) || self.section_access_for_address(address).is_some()
    }

    /// Whether `address` holds maintainer/reviewer read-write standing: a
    /// catch-all maintainer (such as THE REST), an `M:` or `R:` entry in
    /// `MAINTAINERS` (unless removed or downgraded via `bugs_access.toml`), or
    /// an explicit `read_write` grant in `bugs_access.toml`. Read-only
    /// `bugs_access.toml` observer grants return `false`.
    pub fn has_read_write_access_for_address(&self, address: &str) -> bool {
        self.is_global_maintainer(address)
            || self
                .section_access_for_address(address)
                .is_some_and(|sections| {
                    sections
                        .values()
                        .any(|&level| level == AccessLevel::ReadWrite)
                })
    }

    /// Whether the address is listed on a section that claims the whole tree,
    /// which today means THE REST and therefore Linus Torvalds.
    ///
    /// Such a maintainer is responsible for every file, so scoping them to the
    /// handful of top-level paths their patterns literally match would be an
    /// accident of the pattern syntax rather than a decision.
    pub fn is_global_maintainer(&self, address: &str) -> bool {
        self.global_addresses
            .contains(&address.trim().to_ascii_lowercase())
    }

    /// Loads and parses MAINTAINERS from a file path.
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)
            .with_context(|| format!("Failed to open MAINTAINERS file at {:?}", path))?;
        let reader = BufReader::new(file);
        Self::from_reader(reader)
    }

    /// Loads and parses MAINTAINERS from a Linux repository path.
    pub fn from_repo<P: AsRef<Path>>(repo_path: P) -> Result<Self> {
        let path = repo_path.as_ref().join("MAINTAINERS");
        Self::from_file(path)
    }

    /// Precedence of git object specs consulted for the authoritative
    /// top-of-trunk `MAINTAINERS` file.
    const TOP_OF_TRUNK_REFS: [&str; 4] = [
        "linus/master:MAINTAINERS",
        "origin/master:MAINTAINERS",
        "master:MAINTAINERS",
        "HEAD:MAINTAINERS",
    ];

    /// Resolves the git blob OID of the top-of-trunk `MAINTAINERS` file without
    /// streaming or parsing its contents. Returns `None` if no candidate ref
    /// exists in `repo_path`.
    pub async fn top_of_trunk_blob_oid_async<P: AsRef<Path>>(repo_path: P) -> Option<String> {
        let repo = repo_path.as_ref();
        for git_ref in Self::TOP_OF_TRUNK_REFS {
            let output = crate::git_cmd::in_dir_async(repo)
                .args([
                    "-c",
                    "safe.bareRepository=all",
                    "rev-parse",
                    "--verify",
                    "-q",
                    git_ref,
                ])
                .output()
                .await;
            if let Ok(out) = output
                && out.status.success()
            {
                let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !oid.is_empty() {
                    return Some(oid);
                }
            }
        }
        None
    }

    /// Loads and parses MAINTAINERS from the top-of-trunk of Linus's tree in the repository.
    /// Tries `linus/master:MAINTAINERS`, `origin/master:MAINTAINERS`, `master:MAINTAINERS`,
    /// `HEAD:MAINTAINERS`, and falls back to reading the `MAINTAINERS` file directly on disk.
    pub fn from_top_of_trunk<P: AsRef<Path>>(repo_path: P) -> Result<Self> {
        let repo = repo_path.as_ref();
        for git_ref in Self::TOP_OF_TRUNK_REFS {
            let oid_output = crate::git_cmd::in_dir(repo)
                .args([
                    "-c",
                    "safe.bareRepository=all",
                    "rev-parse",
                    "--verify",
                    "-q",
                    git_ref,
                ])
                .output();
            let Some(oid) = oid_output.ok().and_then(|out| {
                out.status.success().then(|| {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    (!s.is_empty()).then_some(s)
                })?
            }) else {
                continue;
            };
            // Reading by resolved blob OID avoids a race with concurrent git
            // fetches so `source_blob_oid` always matches the exact bytes parsed.
            let output = crate::git_cmd::in_dir(repo)
                .args(["-c", "safe.bareRepository=all", "cat-file", "blob", &oid])
                .output();
            if let Ok(out) = output
                && out.status.success()
                && !out.stdout.is_empty()
            {
                info!(
                    "Loaded MAINTAINERS from top-of-trunk ref {} (blob {})",
                    git_ref, oid
                );
                let reader = BufReader::new(&out.stdout[..]);
                let mut idx = Self::from_reader(reader)?;
                idx.source_blob_oid = Some(oid);
                return Ok(idx);
            }
        }

        // Fallback: Read file directly on disk
        let file_path = repo.join("MAINTAINERS");
        if file_path.exists() {
            info!(
                "Falling back to loading MAINTAINERS directly from {:?}",
                file_path
            );
            return Self::from_file(&file_path);
        }

        Err(anyhow::anyhow!(
            "Failed to locate or read MAINTAINERS from repository at {:?}",
            repo
        ))
    }

    /// Parses MAINTAINERS entries from a buffered reader.
    pub fn from_reader<R: BufRead>(reader: R) -> Result<Self> {
        let mut sections = Vec::new();
        let mut current_name = String::new();
        let mut current_files = Vec::new();
        let mut current_excludes = Vec::new();
        let mut current_regexes = Vec::new();
        let mut current_lists = Vec::new();
        let mut current_maintainers = Vec::new();
        let mut current_m_maintainers = Vec::new();
        let mut current_r_reviewers = Vec::new();
        let mut current_trees = Vec::new();
        let mut current_catch_all = false;

        let mut in_header = true;

        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();

            if in_header {
                if trimmed.eq_ignore_ascii_case("maintainers list") {
                    in_header = false;
                }
                continue; // Skip everything else in the header
            }

            if trimmed.is_empty() {
                if !current_name.is_empty()
                    && (!current_files.is_empty()
                        || !current_regexes.is_empty()
                        || !current_lists.is_empty()
                        || !current_trees.is_empty())
                {
                    sections.push(MaintainerSection {
                        name: current_name.clone(),
                        files: std::mem::take(&mut current_files),
                        excludes: std::mem::take(&mut current_excludes),
                        regexes: std::mem::take(&mut current_regexes),
                        mailing_lists: std::mem::take(&mut current_lists),
                        maintainers: std::mem::take(&mut current_maintainers),
                        m_maintainers: std::mem::take(&mut current_m_maintainers),
                        r_reviewers: std::mem::take(&mut current_r_reviewers),
                        trees: std::mem::take(&mut current_trees),
                        catch_all: std::mem::take(&mut current_catch_all),
                    });
                } else {
                    current_files.clear();
                    current_excludes.clear();
                    current_regexes.clear();
                    current_lists.clear();
                    current_maintainers.clear();
                    current_m_maintainers.clear();
                    current_r_reviewers.clear();
                    current_trees.clear();
                    current_catch_all = false;
                }
                current_name.clear();
                continue;
            }

            // Skip leading comments
            if trimmed.starts_with('#') {
                continue;
            }

            // Check for tag line: `[A-Z]: <value>`
            if let Some((tag, value)) = trimmed.split_once(':')
                && tag.len() == 1
                && tag.chars().next().unwrap().is_ascii_uppercase()
            {
                let val = value.trim();
                match tag {
                    "F" => {
                        // A pattern of "*" or "*/" is how the file spells "the
                        // whole tree"; neither survives compilation as such.
                        current_catch_all |= val == "*" || val == "*/";
                        // "*/" would now compile to a glob over every nested
                        // file. The catch-all flag already carries what it
                        // means, and matching it would attribute every file
                        // (and copy the section's list on every patch), so it
                        // is not compiled, keeping the section's matches to
                        // the top-level files "*" covers.
                        if val != "*/" {
                            current_files.push(CompiledPattern::compile(val));
                        }
                    }
                    "X" => {
                        current_excludes.push(CompiledPattern::compile(val));
                    }
                    "N" => {
                        if let Ok(re) = Regex::new(val) {
                            current_regexes.push(re);
                        }
                    }
                    "L" => {
                        // Extract email address from `L: list@vger.kernel.org (open list)`
                        let email = val
                            .split_whitespace()
                            .next()
                            .unwrap_or(val)
                            .trim_matches(['<', '>', '(', ')'])
                            .to_string();
                        if !email.is_empty() {
                            current_lists.push(email);
                        }
                    }
                    "M" => {
                        current_maintainers.push(val.to_string());
                        current_m_maintainers.push(val.to_string());
                    }
                    "R" => {
                        current_maintainers.push(val.to_string());
                        current_r_reviewers.push(val.to_string());
                    }
                    "T" => {
                        if let Some(rest) = val.strip_prefix("git ") {
                            let parts: Vec<&str> = rest.split_whitespace().collect();
                            if !parts.is_empty() {
                                let url = parts[0].to_string();
                                let branch = parts.get(1).map(|s| s.to_string());
                                current_trees.push((url, branch));
                            }
                        }
                    }
                    _ => {}
                }
            } else if current_name.is_empty()
                && !trimmed.starts_with("---")
                && !trimmed.starts_with("===")
            {
                // Section title
                current_name = trimmed.to_string();
            }
        }

        if !current_name.is_empty()
            && (!current_files.is_empty()
                || !current_regexes.is_empty()
                || !current_lists.is_empty()
                || !current_trees.is_empty())
        {
            sections.push(MaintainerSection {
                name: current_name,
                files: current_files,
                excludes: current_excludes,
                regexes: current_regexes,
                mailing_lists: current_lists,
                maintainers: current_maintainers,
                m_maintainers: current_m_maintainers,
                r_reviewers: current_r_reviewers,
                trees: current_trees,
                catch_all: current_catch_all,
            });
        }

        info!("Loaded and indexed {} MAINTAINERS sections", sections.len());
        Ok(Self::from_sections(sections))
    }

    /// Builds a [`FileMatcher`] for matching many paths against this index.
    pub fn file_matcher(&self) -> FileMatcher<'_> {
        FileMatcher::new(&self.sections)
    }

    /// Builds an [`OwnedFileMatcher`] backed by this `Arc<MaintainersIndex>`.
    pub fn owned_file_matcher(self: &Arc<Self>) -> OwnedFileMatcher {
        OwnedFileMatcher::new(Arc::clone(self))
    }

    /// Matches a single file path against all MAINTAINERS sections.
    /// Returns matched section names ordered by pattern specificity (deepest match first).
    pub fn match_file(&self, file_path: &str) -> Vec<String> {
        let mut matches: Vec<(&MaintainerSection, usize)> = Vec::new();
        for section in &self.sections {
            if let Some(depth) = section.match_file(file_path) {
                matches.push((section, depth));
            }
        }

        // Sort by depth descending (most specific first), then alphabetically by name
        matches.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));

        matches
            .into_iter()
            .map(|(sec, _)| sec.name.clone())
            .collect()
    }

    /// Matches a collection of file paths against all MAINTAINERS sections.
    /// Returns the deduplicated union of all matched subsystem names.
    pub fn match_files<I, S>(&self, file_paths: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut matched_names = Vec::new();
        let mut seen = HashSet::new();

        for file_path in file_paths {
            let path = file_path.as_ref();
            for sub in self.match_file(path) {
                if seen.insert(sub.clone()) {
                    matched_names.push(sub);
                }
            }
        }

        matched_names
    }

    /// Returns all mailing list email addresses for the specified file paths.
    pub fn match_mailing_lists<I, S>(&self, file_paths: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut lists = Vec::new();
        let mut seen = HashSet::new();

        for file_path in file_paths {
            let path = file_path.as_ref();
            for section in &self.sections {
                if section.match_file(path).is_some() {
                    for list in &section.mailing_lists {
                        if seen.insert(list.clone()) {
                            lists.push(list.clone());
                        }
                    }
                }
            }
        }

        lists
    }

    /// Returns the number of parsed sections in the index.
    pub fn len(&self) -> usize {
        self.sections.len()
    }

    /// Returns true if the index is empty.
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Returns a reference to all parsed sections.
    pub fn sections(&self) -> &[MaintainerSection] {
        &self.sections
    }
}

static GLOBAL_MAINTAINERS: RwLock<Option<Arc<MaintainersIndex>>> = RwLock::new(None);

/// Initializes the global MAINTAINERS index loaded from the top-of-trunk of Linus's tree.
/// Sets the index only if none is installed yet.
pub fn init_global_maintainers(index: Arc<MaintainersIndex>) {
    let mut guard = GLOBAL_MAINTAINERS.write().unwrap();
    if guard.is_none() {
        *guard = Some(index);
    }
}

/// Atomically replaces the global MAINTAINERS index (used when `GitSyncWorker`
/// fetches an updated top-of-trunk `MAINTAINERS` blob).
pub fn replace_global_maintainers(index: Arc<MaintainersIndex>) {
    let mut guard = GLOBAL_MAINTAINERS.write().unwrap();
    *guard = Some(index);
}

/// Clears the global MAINTAINERS index. Intended for test cleanup.
pub fn clear_global_maintainers() {
    let mut guard = GLOBAL_MAINTAINERS.write().unwrap();
    *guard = None;
}

/// Returns a reference to the global immutable MAINTAINERS index.
pub fn get_global_maintainers() -> Option<Arc<MaintainersIndex>> {
    GLOBAL_MAINTAINERS.read().unwrap().clone()
}

/// Serializes tests that depend on the global index.
///
/// The index is process wide and the unit tests share one process, so a test
/// that installs an index races both the test that clears it and any test that
/// merely reads it. Every test that touches [`init_global_maintainers`],
/// [`clear_global_maintainers`], or code that consults the index must hold
/// this for its whole body.
///
/// Async aware, because most of those tests await between installing the index
/// and asserting on what it produced. Blocking tests take it with
/// `blocking_lock`, which is sound only because they have no runtime of their
/// own to stall.
#[cfg(test)]
pub static GLOBAL_INDEX_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The MAINTAINERS sections that own the files a diff touches.
///
/// This is the one place that turns changed code into the people responsible
/// for it, so that every caller attributing a patchset agrees on the answer.
///
/// An empty result means nobody was identified, and callers must read it that
/// way. It is returned both when no index is loaded and when nothing matched,
/// and the two are deliberately indistinguishable: a caller that could tell
/// them apart would be tempted to fall back to something weaker, such as a
/// directory prefix, and a directory prefix names nobody. Attributing a series
/// to a guess is worse than attributing it to no one, because the guess would
/// silently hand the series' transcripts to whoever happened to match.
///
/// The result includes upstream grant sections, marked as such, so that the
/// maintainers holding a grant over these files get the same access.
pub fn sections_for_diff(diff: &str) -> Vec<AttributedSubsystem> {
    let files = crate::baseline::extract_files_from_diff(diff);
    if files.is_empty() {
        return Vec::new();
    }
    match get_global_maintainers() {
        Some(index) => index.attribute_files(&files),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_matcher_agrees_with_match_file() {
        let maintainers = "\
Maintainers List
----------------

ARM PORT
M:\tA <a@example.com>
F:\tarch/arm/
F:\tarch/*/include/asm/io.h
X:\tarch/arm/boot/dts/

ARM DTS
M:\tB <b@example.com>
F:\tarch/arm/boot/dts/*
F:\tarch/arm/boot/dts/**/*.dtsi

NET
M:\tC <c@example.com>
F:\tnet/
F:\tinclude/net/*
F:\t*/net/*.h
F:\t./drivers/net/Kconfig
X:\tnet/sched/
N:\tnetdev

SCHED
M:\tD <d@example.com>
F:\tnet/sched/sch_?fq.c
N:\t[^a-z]sched[^a-z]

TOPLEVEL
M:\tE <e@example.com>
F:\tMakefile
F:\t*.txt

THE REST
M:\tF <f@example.com>
F:\t*
F:\t*/
";
        let index = Arc::new(MaintainersIndex::from_reader(maintainers.as_bytes()).unwrap());
        let matcher = index.file_matcher();
        let owned_matcher = index.owned_file_matcher();
        let paths = [
            "arch/arm/kernel/setup.c",
            "arch/arm/boot/dts/foo.dts",
            "arch/arm/boot/dts/vendor/board.dtsi",
            "arch/x86/include/asm/io.h",
            "arch/x86/include/asm/io.c",
            "net/core/dev.c",
            "net/sched/sch_ffq.c",
            "net/sched/sch_fq.c",
            "net/sched/cls_api.c",
            "include/net/sock.h",
            "include/net/sub/x.h",
            "drivers/net/Kconfig",
            "./drivers/net/Kconfig",
            "drivers/infiniband/net/netdev_x.h",
            "tools/netdev/main.c",
            "Makefile",
            "README.txt",
            "Documentation/x.txt",
            "lib/sched/x.c",
            "kernel/fork.c",
        ];
        for path in paths {
            let expected = index.match_file(path);
            assert_eq!(
                matcher.match_file(path),
                expected,
                "matchers disagree for {path}"
            );
            assert_eq!(
                owned_matcher.match_file(path),
                expected,
                "owned matcher disagrees for {path}"
            );
        }
        assert!(
            matcher
                .match_file("net/sched/cls_api.c")
                .contains(&"SCHED".to_string())
        );
        assert!(
            !matcher
                .match_file("net/sched/cls_api.c")
                .contains(&"NET".to_string())
        );
    }

    const SAMPLE_MAINTAINERS: &str = r#"
Maintainers List
===================

NETWORKING [GENERAL]
M:	David S. Miller <davem@davemloft.net>
L:	netdev@vger.kernel.org
S:	Maintained
F:	net/
F:	include/linux/net*
X:	net/ipv6/


NETWORKING [IPV6]
M:	Alexey Kuznetsov <kuznet@ms2.inr.ac.ru>
L:	netdev@vger.kernel.org
S:	Maintained
F:	net/ipv6/

INTEL E1000 NETWORK DRIVER
M:	Jesse Brandeburg <jesse.brandeburg@intel.com>
L:	netdev@vger.kernel.org
S:	Supported
F:	drivers/net/ethernet/intel/e1000/
X:	drivers/net/ethernet/intel/e1000/e1000_osdep.h

BTRFS FILE SYSTEM
M:	Chris Mason <clm@fb.com>
L:	linux-btrfs@vger.kernel.org
S:	Maintained
F:	fs/btrfs/
N:	btrfs

MEMORY MANAGEMENT
M:	Andrew Morton <akpm@linux-foundation.org>
R:	Chris Mason <clm@fb.com>
L:	linux-mm@kvack.org
S:	Maintained
F:	mm/
F:	include/linux/mm*

THE REST
M:	Linus Torvalds <torvalds@linux-foundation.org>
S:	Buried alive in reporters
F:	*
F:	*/
"#;

    #[test]
    fn test_maintainer_address_handles_the_shapes_that_occur() {
        // Every shape below appears verbatim in the kernel MAINTAINERS file.
        assert_eq!(
            maintainer_address("Linus Torvalds <torvalds@linux-foundation.org>").as_deref(),
            Some("torvalds@linux-foundation.org")
        );
        assert_eq!(
            maintainer_address("\"Rafael J. Wysocki\" <rafael@kernel.org>").as_deref(),
            Some("rafael@kernel.org")
        );
        assert_eq!(
            maintainer_address("linux@roeck-us.net").as_deref(),
            Some("linux@roeck-us.net")
        );
        // The address is compared against whatever a person types into the
        // sign-in form, so case must not decide whether they get in.
        assert_eq!(
            maintainer_address("Guenter Roeck <LINUX@Roeck-us.NET>").as_deref(),
            Some("linux@roeck-us.net")
        );
    }

    #[test]
    fn test_maintainer_address_rejects_entries_that_are_not_addresses() {
        for entry in [
            "",
            "Just A Name",
            "<>",
            "Name <>",
            "Name <not an address>",
            "@no-local-part.org",
            "two@addresses@example.org",
            "no-dot@localhost",
        ] {
            assert_eq!(maintainer_address(entry), None, "entry: {entry:?}");
        }
    }

    #[test]
    fn test_section_maintainer_addresses_are_extracted() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        let btrfs = index
            .sections()
            .iter()
            .find(|s| s.name == "BTRFS FILE SYSTEM")
            .unwrap();
        assert_eq!(
            btrfs.maintainer_addresses().collect::<Vec<_>>(),
            vec!["clm@fb.com".to_string()]
        );
    }

    #[test]
    fn test_parse_maintainers() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        assert_eq!(index.len(), 6);
    }

    #[test]
    fn test_subsystems_for_address_covers_maintainers_and_reviewers() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        // Listed once as a maintainer and once as a reviewer; both count.
        assert_eq!(
            index
                .subsystems_for_address("clm@fb.com")
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                "BTRFS FILE SYSTEM".to_string(),
                "MEMORY MANAGEMENT".to_string()
            ]
        );
        // The address arrives from a sign-in form, not from the file.
        assert!(index.subsystems_for_address("  CLM@FB.COM ").is_some());
        assert!(index.subsystems_for_address("nobody@example.org").is_none());
    }

    #[test]
    fn test_catch_all_section_confers_global_scope() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        assert!(index.is_global_maintainer("torvalds@linux-foundation.org"));
        // A subsystem maintainer, however senior, is not global.
        assert!(!index.is_global_maintainer("akpm@linux-foundation.org"));
        assert!(!index.is_global_maintainer("nobody@example.org"));
    }

    #[test]
    fn test_bugs_access_path_grants_widen_access_attribution_only() {
        let maintainers = "\
Maintainers List
----------------

ARM AND ARM64 SoC SUB-ARCHITECTURES (COMMON PARTS)
M:\tArnd <arnd@example.com>
F:\tarch/arm64/boot/dts/Makefile

ARM/QUALCOMM SUPPORT
M:\tBjorn <bjorn@example.com>
L:\tlinux-arm-msm@example.com
F:\tdrivers/soc/qcom/
F:\tdrivers/watchdog/gunyah_wdt.c

THE REST
M:\tLinus <linus@example.com>
F:\t*
F:\t*/
";
        let mut index = MaintainersIndex::from_reader(maintainers.as_bytes()).unwrap();
        let soc = "ARM AND ARM64 SoC SUB-ARCHITECTURES (COMMON PARTS)";
        let kept = index.set_bugs_access(vec![
            // Matched case insensitively, stored as MAINTAINERS spells it.
            RawAccessGrant {
                section: Some(soc.to_ascii_lowercase()),
                paths: vec!["arch/*/boot/dts/".into(), "drivers/soc/".into()],
                ..Default::default()
            },
            // Typo / missing section with no emails is dropped.
            RawAccessGrant {
                section: Some("NO SUCH SECTION".into()),
                paths: vec!["drivers/".into()],
                ..Default::default()
            },
            // Catch-all section is dropped.
            RawAccessGrant {
                section: Some("THE REST".into()),
                paths: vec!["drivers/".into()],
                ..Default::default()
            },
            // Catch-all path pattern is dropped.
            RawAccessGrant {
                section: Some(soc.into()),
                paths: vec!["*/".into()],
                ..Default::default()
            },
            // Ambiguous paths + emails on an existing MAINTAINERS section without
            // replace_paths or replace_emails is dropped.
            RawAccessGrant {
                section: Some(soc.into()),
                paths: vec!["drivers/soc/".into()],
                read: vec!["extra@example.com".into()],
                ..Default::default()
            },
        ]);
        assert_eq!(kept, 1);

        let smem = ["drivers/soc/qcom/smem.c"];
        assert_eq!(index.bugs_access_sections(smem), vec![soc]);
        assert_eq!(
            index.attribute_files(smem),
            vec![
                AttributedSubsystem::from_maintainers("ARM/QUALCOMM SUPPORT"),
                AttributedSubsystem::from_upstream_grant(soc),
            ]
        );
        // Path precise: the platform section's other files are not granted.
        assert!(
            index
                .bugs_access_sections(["drivers/watchdog/gunyah_wdt.c"])
                .is_empty()
        );
        // Ownership, and everything derived from it, is unchanged.
        assert_eq!(index.match_files(smem), vec!["ARM/QUALCOMM SUPPORT"]);
        assert_eq!(
            index.match_mailing_lists(smem),
            vec!["linux-arm-msm@example.com"]
        );

        let before = index.bugs_access_fingerprint();
        index.set_bugs_access(vec![RawAccessGrant {
            section: Some(soc.into()),
            paths: vec!["drivers/soc/".into(), "arch/*/boot/dts/".into()],
            ..Default::default()
        }]);
        assert_eq!(index.bugs_access_fingerprint(), before);
        index.set_bugs_access(Vec::new());
        assert!(!index.has_bugs_access_path_rules());
        assert_ne!(index.bugs_access_fingerprint(), before);
        assert!(index.bugs_access_sections(smem).is_empty());
    }

    #[test]
    fn test_bugs_access_email_grants_and_overrides_keep_fingerprint_clean() {
        let mut index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        let baseline_fp = index.bugs_access_fingerprint();

        let kept = index.set_bugs_access(vec![
            RawAccessGrant {
                section: Some("BTRFS FILE SYSTEM".into()),
                read: vec![
                    "Reader Dev <reader@example.org>".into(),
                    "promoted@example.org".into(),
                ],
                read_write: vec!["promoted@example.org".into(), "rw@example.org".into()],
                ..Default::default()
            },
            // Replace MEMORY MANAGEMENT emails: clm@fb.com loses MEMORY MANAGEMENT
            // while keeping BTRFS FILE SYSTEM.
            RawAccessGrant {
                section: Some("MEMORY MANAGEMENT".into()),
                replace_emails: true,
                read: vec!["mm-triage@example.org".into()],
                ..Default::default()
            },
            // Replace NETWORKING [GENERAL] emails completely: davem loses all standing.
            RawAccessGrant {
                section: Some("NETWORKING [GENERAL]".into()),
                replace_emails: true,
                read_write: vec!["net-delegate@example.org".into()],
                ..Default::default()
            },
        ]);
        assert_eq!(kept, 3);
        // Email-only changes produce zero path rules and keep the fingerprint identical.
        assert!(!index.has_bugs_access_path_rules());
        assert_eq!(index.bugs_access_fingerprint(), baseline_fp);

        // Existing Btrfs maintainer retains ReadWrite on BTRFS, loses MEMORY MANAGEMENT.
        let clm = index.section_access_for_address("clm@fb.com").unwrap();
        assert_eq!(clm.get("BTRFS FILE SYSTEM"), Some(&AccessLevel::ReadWrite));
        assert!(!clm.contains_key("MEMORY MANAGEMENT"));

        // Added developers receive Read vs ReadWrite (with ReadWrite winning on overlap).
        assert_eq!(
            index
                .section_access_for_address("reader@example.org")
                .unwrap()
                .get("BTRFS FILE SYSTEM"),
            Some(&AccessLevel::Read)
        );
        assert_eq!(
            index
                .section_access_for_address("promoted@example.org")
                .unwrap()
                .get("BTRFS FILE SYSTEM"),
            Some(&AccessLevel::ReadWrite)
        );
        assert_eq!(
            index
                .section_access_for_address("rw@example.org")
                .unwrap()
                .get("BTRFS FILE SYSTEM"),
            Some(&AccessLevel::ReadWrite)
        );
        assert!(index.has_access_for_address("reader@example.org"));

        assert!(
            index
                .section_access_for_address("davem@davemloft.net")
                .is_none()
        );
        assert!(!index.has_access_for_address("davem@davemloft.net"));
        assert_eq!(
            index
                .section_access_for_address("net-delegate@example.org")
                .unwrap()
                .get("NETWORKING [GENERAL]"),
            Some(&AccessLevel::ReadWrite)
        );
        assert_eq!(
            index
                .section_access_for_address("mm-triage@example.org")
                .unwrap()
                .get("MEMORY MANAGEMENT"),
            Some(&AccessLevel::Read)
        );
    }

    #[test]
    fn test_bugs_access_path_overrides_custom_and_anonymous_sections() {
        let mut index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        let kept = index.set_bugs_access(vec![
            // Narrow BTRFS FILE SYSTEM by excluding fs/btrfs/tests/, and grant
            // read-only extra paths over fs/iomap/.
            RawAccessGrant {
                section: Some("BTRFS FILE SYSTEM".into()),
                exclude_paths: vec!["fs/btrfs/tests/".into()],
                ..Default::default()
            },
            RawAccessGrant {
                section: Some("BTRFS FILE SYSTEM".into()),
                paths: vec!["fs/iomap/".into()],
                access: Some(AccessLevel::Read),
                ..Default::default()
            },
            // Custom named section with both read and read_write lists.
            RawAccessGrant {
                section: Some("BTRFS ZONED".into()),
                paths: vec!["fs/btrfs/zoned.*".into()],
                read: vec!["zoned-reader@example.org".into()],
                read_write: vec!["zoned-lead@example.org".into()],
                ..Default::default()
            },
            // `access` on a custom section is dropped rather than merged into read_write.
            RawAccessGrant {
                section: Some("BTRFS ZONED".into()),
                paths: vec!["fs/iomap/".into()],
                access: Some(AccessLevel::Read),
                ..Default::default()
            },
            // Anonymous standalone grant.
            RawAccessGrant {
                paths: vec!["unclaimed/".into()],
                read: vec!["unclaimed@example.org".into()],
                ..Default::default()
            },
        ]);
        assert_eq!(kept, 4);

        let override_key = "bugs_access::override:BTRFS FILE SYSTEM";
        let path_read_key = "bugs_access::path_read:BTRFS FILE SYSTEM";
        let custom_key = "bugs_access::custom:btrfs zoned";
        // clm@fb.com now holds the override key (ReadWrite) and path_read key (Read)
        // on BTRFS rather than the raw title, so raw MAINTAINERS rows on excluded
        // files cannot leak access.
        let clm = index.section_access_for_address("clm@fb.com").unwrap();
        assert!(!clm.contains_key("BTRFS FILE SYSTEM"));
        assert_eq!(clm.get(override_key), Some(&AccessLevel::ReadWrite));
        assert_eq!(clm.get(path_read_key), Some(&AccessLevel::Read));

        assert_eq!(
            index.bugs_access_sections(["fs/btrfs/inode.c"]),
            vec![override_key]
        );
        assert_eq!(
            index.bugs_access_sections(["fs/iomap/buffered-io.c"]),
            vec![path_read_key]
        );
        assert!(
            index
                .bugs_access_sections(["fs/btrfs/tests/extent-io-tests.c"])
                .is_empty()
        );
        assert_eq!(
            index.bugs_access_sections(["fs/btrfs/zoned.c"]),
            vec![override_key, custom_key]
        );
        assert_eq!(
            index
                .section_access_for_address("zoned-reader@example.org")
                .unwrap()
                .get(custom_key),
            Some(&AccessLevel::Read)
        );
        assert_eq!(
            index
                .section_access_for_address("zoned-lead@example.org")
                .unwrap()
                .get(custom_key),
            Some(&AccessLevel::ReadWrite)
        );
        // Displayed MAINTAINERS matching stays untouched.
        assert_eq!(
            index.match_files(["fs/btrfs/tests/extent-io-tests.c"]),
            vec!["BTRFS FILE SYSTEM"]
        );

        // Non-MAINTAINERS project index reconciles standalone grants cleanly.
        let mut non_linux = MaintainersIndex::without_maintainers();
        assert!(non_linux.is_ready_for_reconcile());
        assert_eq!(
            non_linux.set_bugs_access(vec![RawAccessGrant {
                paths: vec!["src/server.rs".into()],
                read: vec!["reviewer@sashiko.dev".into()],
                ..Default::default()
            }]),
            1
        );
        assert!(non_linux.has_access_for_address("reviewer@sashiko.dev"));
        assert_eq!(non_linux.bugs_access_sections(["src/server.rs"]).len(), 1);
    }

    #[test]
    fn test_wildcard_directory_patterns_match_their_subtree() {
        let maintainers = "\
Maintainers List
----------------

DT
M:\tA <a@example.com>
F:\tarch/*/boot/dts/
X:\tarch/*/boot/dts/excluded/

BPF JIT
M:\tB <b@example.com>
F:\tarch/*/net/*

THE REST
M:\tC <c@example.com>
F:\t*
F:\t*/
";
        let index = MaintainersIndex::from_reader(maintainers.as_bytes()).unwrap();
        let matcher = index.file_matcher();
        let cases: &[(&str, &[&str])] = &[
            ("arch/arm64/boot/dts/qcom/sm8650.dtsi", &["DT"]),
            ("arch/arm/boot/dts/board.dts", &["DT"]),
            ("arch/arm64/boot/dts/excluded/x.dts", &[]),
            ("arch/arm64/kernel/setup.c", &[]),
            ("arch/x86/net/bpf_jit_comp.c", &["BPF JIT"]),
            ("arch/x86/net/sub/file.c", &[]),
            // "*/" is the catch-all spelling and keeps matching only what
            // "*" does: top-level files.
            ("Makefile", &["THE REST"]),
        ];
        for (path, expected) in cases {
            assert_eq!(index.match_file(path), *expected, "match_file({path})");
            assert_eq!(matcher.match_file(path), *expected, "matcher({path})");
        }
        assert!(index.is_global_maintainer("c@example.com"));
    }

    #[test]
    fn test_match_single_file_subsystems() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();

        // net/core/dev.c should match NETWORKING [GENERAL]
        let net_subs = index.match_file("net/core/dev.c");
        assert_eq!(net_subs, vec!["NETWORKING [GENERAL]"]);

        // net/ipv6/ip6_output.c should match NETWORKING [IPV6] (excluded from NETWORKING [GENERAL])
        let ipv6_subs = index.match_file("net/ipv6/ip6_output.c");
        assert_eq!(ipv6_subs, vec!["NETWORKING [IPV6]"]);

        // drivers/net/ethernet/intel/e1000/e1000_main.c should match INTEL E1000 NETWORK DRIVER
        let e1000_subs = index.match_file("drivers/net/ethernet/intel/e1000/e1000_main.c");
        assert_eq!(e1000_subs, vec!["INTEL E1000 NETWORK DRIVER"]);

        // Excluded file in e1000
        let e1000_osdep = index.match_file("drivers/net/ethernet/intel/e1000/e1000_osdep.h");
        assert!(e1000_osdep.is_empty());

        // fs/btrfs/inode.c should match BTRFS FILE SYSTEM
        let btrfs_subs = index.match_file("fs/btrfs/inode.c");
        assert_eq!(btrfs_subs, vec!["BTRFS FILE SYSTEM"]);
    }

    #[test]
    fn test_match_multiple_files_multi_subsystem() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();

        let files = vec![
            "drivers/net/ethernet/intel/e1000/e1000_main.c",
            "fs/btrfs/inode.c",
            "mm/memory.c",
        ];

        let subs = index.match_files(&files);
        assert_eq!(subs.len(), 3);
        assert!(subs.contains(&"INTEL E1000 NETWORK DRIVER".to_string()));
        assert!(subs.contains(&"BTRFS FILE SYSTEM".to_string()));
        assert!(subs.contains(&"MEMORY MANAGEMENT".to_string()));
    }

    #[test]
    fn test_match_mailing_lists() {
        let index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();

        let files = vec![
            "drivers/net/ethernet/intel/e1000/e1000_main.c",
            "fs/btrfs/inode.c",
        ];

        let lists = index.match_mailing_lists(&files);
        assert!(lists.contains(&"netdev@vger.kernel.org".to_string()));
        assert!(lists.contains(&"linux-btrfs@vger.kernel.org".to_string()));
    }

    /// Also covers `sections_for_diff`, which reads the same global index.
    #[test]
    fn test_global_maintainers_lifecycle() {
        let _guard = GLOBAL_INDEX_TEST_LOCK.blocking_lock();
        // init only fills an empty slot, so start from one.
        clear_global_maintainers();

        let mut index = MaintainersIndex::from_reader(SAMPLE_MAINTAINERS.as_bytes()).unwrap();
        index.set_bugs_access(vec![RawAccessGrant {
            section: Some("BTRFS FILE SYSTEM".into()),
            paths: vec!["net/core/".into()],
            ..Default::default()
        }]);
        let arc = Arc::new(index);
        init_global_maintainers(arc.clone());

        let retrieved = get_global_maintainers().expect("Expected global maintainers to be set");
        assert_eq!(retrieved.len(), 6);
        assert_eq!(
            retrieved.match_file("fs/btrfs/inode.c"),
            vec!["BTRFS FILE SYSTEM"]
        );

        // A diff is attributed to the sections owning every file it touches.
        let diff = "diff --git a/fs/btrfs/inode.c b/fs/btrfs/inode.c\n\
                    @@ -1 +1 @@\n\
                    diff --git a/net/core/dev.c b/net/core/dev.c\n\
                    @@ -1 +1 @@\n";
        // Upstream grant sections follow, marked as such.
        assert_eq!(
            sections_for_diff(diff),
            vec![
                AttributedSubsystem::from_maintainers("BTRFS FILE SYSTEM"),
                AttributedSubsystem::from_maintainers("NETWORKING [GENERAL]"),
                AttributedSubsystem::from_upstream_grant("BTRFS FILE SYSTEM"),
            ]
        );

        // A file no section claims attributes the diff to nobody rather than
        // to a directory prefix standing in for one.
        assert!(
            sections_for_diff("diff --git a/unclaimed/thing.c b/unclaimed/thing.c\n").is_empty()
        );

        clear_global_maintainers();
        assert!(get_global_maintainers().is_none());

        // Without an index nothing is attributed, so a series ingested before
        // MAINTAINERS loads stays closed rather than open.
        assert!(sections_for_diff(diff).is_empty());
    }

    /// Returns before the global index is consulted, so this cannot race the
    /// test above.
    #[test]
    fn test_sections_for_diff_without_file_names() {
        assert!(sections_for_diff("").is_empty());
        assert!(sections_for_diff("just a cover letter body\n").is_empty());
    }

    #[test]
    fn test_m_maintainers_and_r_reviewers_distinguished() {
        let content = "\
Maintainers List
----------------

SUBSYSTEM ALPHA
M:\tPrimary Maintainer <maint@example.com>
R:\tDesignated Reviewer <rev@example.com>
F:\tdrivers/alpha/
";
        let idx = MaintainersIndex::from_reader(content.as_bytes()).unwrap();
        let section = &idx.sections()[0];
        assert_eq!(
            section.m_maintainer_addresses().collect::<Vec<_>>(),
            vec!["maint@example.com".to_string()]
        );
        assert_eq!(
            section.r_reviewer_addresses().collect::<Vec<_>>(),
            vec!["rev@example.com".to_string()]
        );
        assert!(idx.subsystems_for_address("maint@example.com").is_some());
        assert!(idx.subsystems_for_address("rev@example.com").is_some());
    }

    #[test]
    fn test_maintainers_sections_fingerprint_ignores_emails_and_tracks_renames() {
        let base = "\
Maintainers List
----------------

MEMORY MAPPING
M:\tAlice <alice@example.org>
F:\tmm/vma.c
";
        let email_only = "\
Maintainers List
----------------

MEMORY MAPPING
M:\tAlice <alice@example.org>
R:\tBob <bob@example.org>
F:\tmm/vma.c
";
        let renamed = "\
Maintainers List
----------------

MEMORY MANAGEMENT - VMA
M:\tAlice <alice@example.org>
F:\tmm/vma.c
";
        let added_path = "\
Maintainers List
----------------

MEMORY MAPPING
M:\tAlice <alice@example.org>
F:\tmm/vma.c
F:\tmm/mmap.c
";

        let i_base = MaintainersIndex::from_reader(base.as_bytes()).unwrap();
        let i_email = MaintainersIndex::from_reader(email_only.as_bytes()).unwrap();
        let i_renamed = MaintainersIndex::from_reader(renamed.as_bytes()).unwrap();
        let i_path = MaintainersIndex::from_reader(added_path.as_bytes()).unwrap();

        assert_eq!(
            i_base.maintainers_sections_fingerprint(),
            i_email.maintainers_sections_fingerprint()
        );
        assert_ne!(
            i_base.maintainers_sections_fingerprint(),
            i_renamed.maintainers_sections_fingerprint()
        );
        assert_ne!(
            i_base.maintainers_sections_fingerprint(),
            i_path.maintainers_sections_fingerprint()
        );

        let matcher = i_path.file_matcher();
        assert_eq!(
            matcher.match_files(["mm/vma.c", "mm/mmap.c"]),
            vec!["MEMORY MAPPING".to_string()]
        );
    }

    #[test]
    fn test_has_read_write_access_for_address() {
        let text = "\
Maintainers List
----------------

MEMORY MAPPING
M:\tAlice <alice@example.org>
R:\tBob <bob@example.org>
L:\tlinux-mm@kvack.org
F:\tmm/

THE REST
M:\tLinus <torvalds@example.org>
F:\t*
";
        let mut idx = MaintainersIndex::from_reader(text.as_bytes()).unwrap();
        idx.set_bugs_access(vec![crate::bugs_access::RawAccessGrant {
            section: Some("MEMORY MAPPING".to_string()),
            read: vec!["observer@example.org".to_string()],
            read_write: vec!["delegate@example.org".to_string()],
            exclude_emails: vec!["bob@example.org".to_string()],
            ..Default::default()
        }]);

        assert!(idx.has_read_write_access_for_address("ALICE@example.org"));
        assert!(idx.has_read_write_access_for_address("torvalds@example.org"));
        assert!(idx.has_read_write_access_for_address("delegate@example.org"));
        assert!(idx.has_access_for_address("observer@example.org"));
        assert!(!idx.has_read_write_access_for_address("observer@example.org"));
        assert!(!idx.has_read_write_access_for_address("bob@example.org"));
        assert!(!idx.has_read_write_access_for_address("linux-mm@kvack.org"));
        assert!(!idx.has_read_write_access_for_address("stranger@example.org"));

        // Without exclusion, R: has ReadWrite standing.
        let plain = MaintainersIndex::from_reader(text.as_bytes()).unwrap();
        assert!(plain.has_read_write_access_for_address("bob@example.org"));
    }
}
