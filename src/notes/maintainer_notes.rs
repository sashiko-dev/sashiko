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

//! Maintainer notes: what a subsystem's maintainers want that the code
//! cannot tell (preferences, policies, conventions, review priorities).
//! Code notes are generated from the source; maintainer notes are written
//! by people, one file per subsystem under `maintainers/` in a project's
//! prompt directory:
//!
//! ```markdown
//! +++
//! title = "Networking Drivers"
//! paths = ["drivers/net/"]
//! symbols = ["ethtool_ops", "netdev_*"]
//! +++
//! # Networking Drivers: maintainer notes
//!
//! - One preference per bullet.
//! ```
//!
//! A review loads every note whose `paths` match a file the patch touches
//! or whose `symbols` match an identifier its diff touches. A path is a
//! directory prefix ending in `/`, an exact file, a glob, or `*` for every
//! patch; a symbol is an identifier, or a prefix ending in `*`.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::maintainers::CompiledPattern;

/// Directory of maintainer notes inside a project's prompt directory.
pub const MAINTAINER_NOTES_RELDIR: &str = "maintainers";

const DELIMITER: &str = "+++";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrontMatter {
    title: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    symbols: Vec<String>,
    #[serde(default)]
    max_sections: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
}

/// One maintainer note.
#[derive(Debug, Clone)]
pub struct MaintainerNote {
    /// File name without `.md`.
    pub name: String,
    pub title: String,
    pub paths: Vec<String>,
    pub symbols: Vec<String>,
    /// Optional cap on the number of sections rendered upfront per patch.
    pub max_sections: Option<usize>,
    /// Optional character budget for upfront section slicing per patch.
    pub max_chars: Option<usize>,
    /// The markdown after the front matter.
    pub body: String,
}

/// Matches a maintainer-note symbol pattern (exact name or `prefix*`) against `identifiers`.
pub(crate) fn symbol_matches(symbol: &str, identifiers: &HashSet<String>) -> bool {
    match symbol.strip_suffix('*') {
        Some(prefix) => identifiers.iter().any(|id| id.starts_with(prefix)),
        None => identifiers.contains(symbol),
    }
}

impl MaintainerNote {
    /// Parses a note from its file contents.
    pub fn parse(name: &str, text: &str) -> Result<Self> {
        let rest = text
            .strip_prefix(DELIMITER)
            .context("a maintainer note must start with a +++ front matter line")?;
        let (front, body) = rest
            .split_once(&format!("\n{DELIMITER}"))
            .context("the front matter has no closing +++ line")?;
        let front: FrontMatter = toml::from_str(front).context("invalid front matter")?;
        if front.title.trim().is_empty() {
            bail!("the front matter needs a title");
        }
        if front.paths.is_empty() && front.symbols.is_empty() {
            bail!("the front matter needs paths or symbols, or the note is never loaded");
        }
        if front.max_sections == Some(0) {
            bail!("max_sections must be at least 1");
        }
        if front.max_chars == Some(0) {
            bail!("max_chars must be at least 1");
        }
        let body = body.trim_start_matches(['\r', '\n']).trim_end().to_string();
        if body.is_empty() {
            bail!("the note has no body");
        }
        Ok(Self {
            name: name.to_string(),
            title: front.title,
            paths: front.paths,
            symbols: front.symbols,
            max_sections: front.max_sections,
            max_chars: front.max_chars,
            body,
        })
    }

    /// Whether the note applies to a patch touching `files` with a diff
    /// touching `identifiers`.
    pub fn applies(&self, files: &[String], identifiers: &HashSet<String>) -> bool {
        let path_match = self.paths.iter().any(|pattern| {
            pattern.trim() == "*" || {
                let compiled = CompiledPattern::compile(pattern);
                files.iter().any(|f| compiled.is_match(f))
            }
        });
        path_match
            || self
                .symbols
                .iter()
                .any(|symbol| symbol_matches(symbol, identifiers))
    }
}

/// Every maintainer note in `prompts_dir`, sorted by name. Notes that fail
/// to parse are skipped with a warning, so one bad note does not cost a
/// review the others.
pub fn load_maintainer_notes(prompts_dir: &Path) -> Vec<MaintainerNote> {
    let dir = prompts_dir.join(MAINTAINER_NOTES_RELDIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".md"))
        else {
            continue;
        };
        let parsed = std::fs::read_to_string(&path)
            .context("unreadable")
            .and_then(|text| MaintainerNote::parse(name, &text));
        match parsed {
            Ok(note) => notes.push(note),
            Err(err) => tracing::warn!("skipping maintainer note {}: {err:#}", path.display()),
        }
    }
    notes.sort_by(|a, b| a.name.cmp(&b.name));
    notes
}

/// Every identifier on a diff's added and removed lines and in its hunk
/// headers. Unlike code-note focusing, short and common names count:
/// maintainer notes name subsystem prefixes such as `skb_` or `bpf`.
pub fn diff_identifiers_all(diff: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut word = String::new();
    for line in diff.lines() {
        let text = if line.starts_with("+++") || line.starts_with("---") {
            continue;
        } else if let Some(rest) = line.strip_prefix("@@") {
            rest.split_once("@@").map_or("", |(_, context)| context)
        } else if let Some(rest) = line.strip_prefix(['+', '-']) {
            rest
        } else {
            continue;
        };
        for c in text.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphanumeric() || c == '_' {
                word.push(c);
            } else if !word.is_empty() {
                if !word.starts_with(|c: char| c.is_ascii_digit()) {
                    out.insert(std::mem::take(&mut word));
                } else {
                    word.clear();
                }
            }
        }
    }
    out
}

/// Every identifier in a source slice (`source`). Unlike code-note focusing,
/// short and common names count so subsystem prefixes such as `skb_` or `bpf`
/// match maintainer notes during active scanning.
pub fn source_identifiers_all(source: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut word = String::new();
    for line in source.lines() {
        for c in line.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphanumeric() || c == '_' {
                word.push(c);
            } else if !word.is_empty() {
                if !word.starts_with(|c: char| c.is_ascii_digit()) {
                    out.insert(std::mem::take(&mut word));
                } else {
                    word.clear();
                }
            }
        }
    }
    out
}

/// Every identifier across all diff lines, including surrounding context lines,
/// used to score section relevance without widening note-level triggers.
pub fn diff_context_identifiers(diff: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut word = String::new();
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git ") {
            continue;
        }
        for c in line.chars().chain(std::iter::once(' ')) {
            if c.is_ascii_alphanumeric() || c == '_' {
                word.push(c);
            } else if !word.is_empty() {
                if !word.starts_with(|c: char| c.is_ascii_digit()) {
                    out.insert(std::mem::take(&mut word));
                } else {
                    word.clear();
                }
            }
        }
    }
    out
}

/// Parsed section inside a structured maintainer specification note.
#[derive(Debug, Clone)]
pub(crate) struct NoteSection {
    pub heading: String,
    pub body: String,
    pub bridge_files: Vec<String>,
    pub bridge_symbols: Vec<String>,
}

fn is_top_category_bullet(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("- ") else {
        return false;
    };
    let trimmed = rest.trim_end();
    trimmed.ends_with(':') && trimmed.len() <= 100 && !trimmed.contains(". ")
}

/// Checks whether `file` matches a bridge file entry `bridge` on an exact path or
/// `/` path-component boundary (rejecting empty entries and partial filename suffixes
/// such as `tx.c` matching `not_tx.c`).
pub(crate) fn path_suffix_matches(file: &str, bridge: &str) -> bool {
    let b = bridge.trim().trim_start_matches('/');
    if b.is_empty() {
        return false;
    }
    if file == b {
        return true;
    }
    file.strip_suffix(b)
        .is_some_and(|prefix| prefix.ends_with('/'))
}

fn is_fence_delimiter(line: &str) -> Option<char> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

/// Splits a maintainer note body into `(preamble, sections)` on `##`/`###`
/// headings (or top-level `- Category:` headers only when the note has no
/// `##`/`###` headings), ignoring lines inside fenced code blocks and
/// extracting optional `<!-- bridge: file=... sym=... -->` hints.
pub(crate) fn split_note_sections(body: &str) -> (String, Vec<NoteSection>) {
    // Only fall back to `- Category:` bullet splitting when the document has
    // no `##`/`###` Markdown headings outside fenced code blocks; otherwise
    // ordinary list-introductory bullets under a heading would cleave the
    // heading from its rules and bridge metadata.
    let has_md_headings = {
        let mut fence: Option<char> = None;
        let mut found = false;
        for line in body.lines() {
            if let Some(ch) = is_fence_delimiter(line) {
                if fence == Some(ch) {
                    fence = None;
                } else if fence.is_none() {
                    fence = Some(ch);
                }
                continue;
            }
            if fence.is_none() && (line.starts_with("## ") || line.starts_with("### ")) {
                found = true;
                break;
            }
        }
        found
    };

    let mut preamble = String::new();
    let mut sections = Vec::new();
    let mut cur: Option<NoteSection> = None;
    let mut parent_h2: Option<(String, Vec<String>, Vec<String>)> = None;
    let mut fence: Option<char> = None;
    let push_if_nonempty = |sections: &mut Vec<NoteSection>, sec: NoteSection| {
        let is_md_heading = sec.heading.starts_with("## ") || sec.heading.starts_with("### ");
        if !is_md_heading || !sec.body.trim().is_empty() {
            sections.push(sec);
        }
    };

    for line in body.lines() {
        if let Some(ch) = is_fence_delimiter(line) {
            if fence == Some(ch) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(ch);
            }
            if let Some(ref mut sec) = cur {
                sec.body.push_str(line);
                sec.body.push('\n');
            } else {
                preamble.push_str(line);
                preamble.push('\n');
            }
            continue;
        }
        let is_h2 = fence.is_none() && line.starts_with("## ");
        let is_h3 = fence.is_none() && line.starts_with("### ");
        let is_bullet = fence.is_none() && !has_md_headings && is_top_category_bullet(line);
        if is_h2 || is_h3 || is_bullet {
            if let Some(sec) = cur.take() {
                if is_h3 && sec.heading.starts_with("## ") {
                    let parent_title = sec
                        .heading
                        .trim_start_matches(['#', ' '])
                        .trim()
                        .to_string();
                    parent_h2 = Some((
                        parent_title,
                        sec.bridge_files.clone(),
                        sec.bridge_symbols.clone(),
                    ));
                }
                push_if_nonempty(&mut sections, sec);
            }
            if is_h2 || is_bullet {
                parent_h2 = None;
                cur = Some(NoteSection {
                    heading: line.to_string(),
                    body: String::new(),
                    bridge_files: Vec::new(),
                    bridge_symbols: Vec::new(),
                });
            } else if let Some((ref p_title, ref p_files, ref p_syms)) = parent_h2 {
                let child_title = line.trim_start_matches(['#', ' ']).trim();
                cur = Some(NoteSection {
                    heading: format!("### {p_title} > {child_title}"),
                    body: String::new(),
                    bridge_files: p_files.clone(),
                    bridge_symbols: p_syms.clone(),
                });
            } else {
                cur = Some(NoteSection {
                    heading: line.to_string(),
                    body: String::new(),
                    bridge_files: Vec::new(),
                    bridge_symbols: Vec::new(),
                });
            }
        } else if fence.is_none()
            && let Some(meta) = line
                .strip_prefix("<!-- bridge:")
                .and_then(|s| s.strip_suffix("-->"))
        {
            if let Some(ref mut sec) = cur {
                for tok in meta.split_whitespace() {
                    if let Some(f) = tok.strip_prefix("file=")
                        && !f.is_empty()
                        && !sec.bridge_files.iter().any(|x| x == f)
                    {
                        sec.bridge_files.push(f.to_string());
                    } else if let Some(s) = tok.strip_prefix("sym=")
                        && !s.is_empty()
                        && !sec.bridge_symbols.iter().any(|x| x == s)
                    {
                        sec.bridge_symbols.push(s.to_string());
                    }
                }
            }
        } else if let Some(ref mut sec) = cur {
            if fence.is_none() && line.starts_with("# ") {
                parent_h2 = None;
            }
            sec.body.push_str(line);
            sec.body.push('\n');
        } else {
            preamble.push_str(line);
            preamble.push('\n');
        }
    }
    if let Some(sec) = cur {
        push_if_nonempty(&mut sections, sec);
    }
    (preamble, sections)
}

const NOTE_SCORE_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "are", "must", "not", "when", "only",
    "struct", "const", "static", "void", "int", "unsigned", "long", "bool", "true", "false",
    "return", "null", "u32", "u64", "u16", "u8", "size", "count", "flags", "type", "status",
    "error", "err", "ret", "dev", "info", "addr", "data",
];

fn subtokens_lower(idents: &HashSet<String>) -> HashSet<String> {
    let mut out = HashSet::new();
    for id in idents {
        let low = id.to_ascii_lowercase();
        if low.len() >= 3 && !NOTE_SCORE_STOPWORDS.contains(&low.as_str()) {
            out.insert(low.clone());
        }
        for part in low.split('_') {
            if part.len() >= 3 && !NOTE_SCORE_STOPWORDS.contains(&part) {
                out.insert(part.to_string());
            }
        }
    }
    out
}

fn score_note_section(
    sec: &NoteSection,
    files: &[String],
    diff_low: &HashSet<String>,
    ctx_low: &HashSet<String>,
    diff_subs: &HashSet<String>,
    ctx_subs: &HashSet<String>,
) -> i64 {
    let mut score: i64 = 0;
    let combined = format!("{}\n{}", sec.heading, sec.body);
    let sec_idents = source_identifiers_all(&combined);
    for sid in &sec_idents {
        if sid.len() < 4 {
            continue;
        }
        let slow = sid.to_ascii_lowercase();
        if NOTE_SCORE_STOPWORDS.contains(&slow.as_str()) {
            continue;
        }
        let specific =
            sid.contains('_') || sid.chars().any(|c| c.is_ascii_uppercase()) || sid.len() >= 6;
        if specific && diff_low.contains(&slow) {
            score += 12;
        } else if specific && ctx_low.contains(&slow) {
            score += 5;
        } else if diff_subs.contains(&slow) {
            score += 3;
        } else if ctx_subs.contains(&slow) {
            score += 1;
        }
    }
    let sec_subs = subtokens_lower(&sec_idents);
    score += (sec_subs.intersection(diff_subs).count() as i64) * 2;
    if sec
        .bridge_files
        .iter()
        .any(|bf| files.iter().any(|f| path_suffix_matches(f, bf)))
    {
        score += 18;
    }
    for bs in &sec.bridge_symbols {
        let bs_low = bs.to_ascii_lowercase();
        if diff_low.contains(&bs_low) {
            score += 15;
        } else if ctx_low.contains(&bs_low) {
            score += 8;
        }
    }
    score
}

/// Slices a large sectioned specification note down to the top sections
/// matching `(files, diff_idents, ctx_idents)` when `max_sections` or
/// `max_chars` is set in front matter, returning the sliced markdown and the
/// headings of the kept sections.
pub(crate) fn slice_note_with_headings(
    note: &MaintainerNote,
    files: &[String],
    diff_idents: &HashSet<String>,
    ctx_idents: &HashSet<String>,
) -> Option<(String, Vec<String>)> {
    if note.max_sections.is_none() && note.max_chars.is_none() {
        return Some((note.body.clone(), Vec::new()));
    }
    let max_sections = note.max_sections.unwrap_or(2);
    let max_chars = note.max_chars.unwrap_or(2400);
    let (preamble, sections) = split_note_sections(&note.body);
    if sections.is_empty() {
        return Some((note.body.clone(), Vec::new()));
    }

    let diff_low: HashSet<String> = diff_idents.iter().map(|s| s.to_ascii_lowercase()).collect();
    let ctx_low: HashSet<String> = ctx_idents.iter().map(|s| s.to_ascii_lowercase()).collect();
    let diff_subs = subtokens_lower(diff_idents);
    let ctx_subs = subtokens_lower(ctx_idents);

    let mut scored: Vec<(i64, usize)> = sections
        .iter()
        .enumerate()
        .filter_map(|(idx, sec)| {
            let s = score_note_section(sec, files, &diff_low, &ctx_low, &diff_subs, &ctx_subs);
            (s > 0).then_some((s, idx))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    if scored.is_empty() {
        return None;
    }

    let mut out = preamble.trim_end().to_string();
    let mut kept_headings = Vec::new();
    let mut used_chars = 0usize;
    let mut count = 0usize;
    for (_, idx) in scored {
        if count >= max_sections {
            break;
        }
        let sec = &sections[idx];
        let chunk_len = sec.heading.len() + sec.body.len() + 2;
        if count > 0 && used_chars + chunk_len > max_chars {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&sec.heading);
        out.push('\n');
        out.push_str(sec.body.trim_end());
        kept_headings.push(sec.heading.clone());
        used_chars += chunk_len;
        count += 1;
    }
    if kept_headings.is_empty() {
        return None;
    }
    Some((out, kept_headings))
}

/// Slices a large sectioned specification note down to the top sections
/// matching `(files, diff_idents, ctx_idents)` when `max_sections` or
/// `max_chars` is set in front matter.
pub fn slice_note_body_for_patch(
    note: &MaintainerNote,
    files: &[String],
    diff_idents: &HashSet<String>,
    ctx_idents: &HashSet<String>,
) -> Option<String> {
    slice_note_with_headings(note, files, diff_idents, ctx_idents).map(|(body, _)| body)
}

/// Renders the review prompt block for `notes`.
pub fn render_maintainer_notes(notes: &[&MaintainerNote]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let mut block = String::from(
        "\n\n<maintainer_notes>\nThese notes record what the maintainers of the subsystems this patch touches expect beyond correctness: their preferences, policies, conventions and review priorities. Apply them when judging the patch; they do not describe how the code works.\n",
    );
    for note in notes {
        let safe_title = note.title.replace('"', "'").replace(['\r', '\n'], " ");
        block.push_str(&format!(
            "\n<maintainer_note subsystem=\"{}\">\n{}\n</maintainer_note>\n",
            safe_title, note.body
        ));
    }
    block.push_str("</maintainer_notes>");
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "+++\ntitle = \"Networking Drivers\"\npaths = [\"drivers/net/\"]\nsymbols = [\"ethtool_ops\", \"netdev_*\"]\n+++\n# Networking Drivers: maintainer notes\n\n- Prefer standard stats.\n";

    #[test]
    fn test_parse_and_apply() {
        let note = MaintainerNote::parse("networking-drivers", NOTE).unwrap();
        assert_eq!(note.title, "Networking Drivers");
        assert!(note.body.starts_with("# Networking Drivers"));

        let none = HashSet::new();
        assert!(note.applies(&["drivers/net/e1000/main.c".to_string()], &none));
        assert!(!note.applies(&["fs/ext4/inode.c".to_string()], &none));
        let ids = HashSet::from(["netdev_priv".to_string()]);
        assert!(note.applies(&[], &ids));
        assert!(note.applies(&[], &HashSet::from(["ethtool_ops".to_string()])));
        assert!(!note.applies(&[], &HashSet::from(["ethtool_ops_x".to_string()])));

        let general = MaintainerNote::parse(
            "general",
            "+++\ntitle = \"General\"\npaths = [\"*\"]\n+++\n- Be kind.\n",
        )
        .unwrap();
        assert!(general.applies(&["any/file.c".to_string()], &none));
    }

    #[test]
    fn test_parse_rejects_bad_notes() {
        for (text, expected) in [
            ("# no front matter", "front matter line"),
            ("+++\ntitle = \"x\"\npaths = [\"a/\"]\n", "closing"),
            ("+++\ntitle = \"x\"\n+++\n- b\n", "paths or symbols"),
            (
                "+++\ntitle = \"x\"\npaths = [\"a/\"]\nextra = 1\n+++\n- b\n",
                "invalid",
            ),
            ("+++\ntitle = \"x\"\npaths = [\"a/\"]\n+++\n\n", "no body"),
        ] {
            let err = format!("{:#}", MaintainerNote::parse("n", text).unwrap_err());
            assert!(err.contains(expected), "expected {expected:?} in {err:?}");
        }
    }

    #[test]
    fn test_diff_identifiers_all_keeps_short_names() {
        let ids = diff_identifiers_all(
            "--- a/x.c\n+++ b/x.c\n@@ -1 +1 @@ int bpf_prog_run(void)\n-\tskb_put(skb, 4);\n+\tret = 0x10;\n context_line(ignored);\n",
        );
        for id in ["bpf_prog_run", "skb_put", "skb", "ret", "int"] {
            assert!(ids.contains(id), "missing {id}");
        }
        assert!(!ids.contains("context_line") && !ids.contains("0x10"));

        let src_ids = source_identifiers_all(
            "static int bpf_prog_run(struct sk_buff *skb) { return 0x10; }\n",
        );
        for id in ["bpf_prog_run", "sk_buff", "skb", "int"] {
            assert!(src_ids.contains(id), "missing {id}");
        }
        assert!(!src_ids.contains("0x10"));
    }

    #[test]
    fn test_render_block() {
        let note = MaintainerNote::parse("n", NOTE).unwrap();
        let block = render_maintainer_notes(&[&note]);
        assert!(block.contains("<maintainer_note subsystem=\"Networking Drivers\">"));
        assert!(block.contains("- Prefer standard stats."));
        assert_eq!(render_maintainer_notes(&[]), "");
    }

    #[test]
    fn test_slice_note_body_for_patch() {
        let raw = "+++\ntitle = \"GPU Spec\"\npaths = [\"drivers/gpu/\"]\nmax_sections = 1\nmax_chars = 600\n+++\n# GPU Spec\n\nIntro line.\n\n## Packet Alpha\n- PACKET3_COND_EXEC requires patching EXEC_COUNT.\n\n## Queue Reset\n<!-- bridge: file=drivers/gpu/reset.c sym=reset_legacy_ring -->\n- MES_API_RESET_QUEUE preserves MQD state.\n";
        let note = MaintainerNote::parse("gpu-spec", raw).unwrap();
        let files = vec!["drivers/gpu/ib.c".to_string()];
        let diff_ids = HashSet::from(["PACKET3_COND_EXEC".to_string()]);
        let ctx_ids = HashSet::new();
        let sliced = slice_note_body_for_patch(&note, &files, &diff_ids, &ctx_ids).unwrap();
        assert!(sliced.contains("## Packet Alpha"));
        assert!(!sliced.contains("## Queue Reset"));

        let bridge_files = vec!["drivers/gpu/reset.c".to_string()];
        let bridge_ids = HashSet::from(["reset_legacy_ring".to_string()]);
        let bridged =
            slice_note_body_for_patch(&note, &bridge_files, &bridge_ids, &ctx_ids).unwrap();
        assert!(bridged.contains("## Queue Reset"));
        assert!(!bridged.contains("## Packet Alpha"));

        // Heading sections must NOT split on list-intro bullets or fenced code blocks,
        // and empty/partial bridge file suffixes must not falsely match.
        let nested_raw = "+++\ntitle = \"Nested\"\npaths = [\"drivers/net/\"]\nmax_sections = 1\n+++\n## Queue Reset\n<!-- bridge: file= sym= file=tx.c -->\n- Reset requirements:\n  - Clear bit 0.\n```sh\n## not a heading\n```\n";
        let nested = MaintainerNote::parse("nested", nested_raw).unwrap();
        let (_, secs) = split_note_sections(&nested.body);
        assert_eq!(secs.len(), 1);
        assert_eq!(secs[0].heading, "## Queue Reset");
        assert_eq!(secs[0].bridge_files, vec!["tx.c"]);
        assert!(secs[0].bridge_symbols.is_empty());
        assert!(secs[0].body.contains("- Reset requirements:"));
        assert!(secs[0].body.contains("## not a heading"));
        assert!(path_suffix_matches("drivers/net/tx.c", "tx.c"));
        assert!(!path_suffix_matches("drivers/net/not_tx.c", "tx.c"));
        assert!(!path_suffix_matches("drivers/net/tx.c", ""));

        // max_sections = 0 and max_chars = 0 must be rejected at parse time.
        let zero_sec = "+++\ntitle = \"Zero\"\npaths = [\"a/\"]\nmax_sections = 0\n+++\n- x\n";
        assert!(MaintainerNote::parse("zero", zero_sec).is_err());
        let zero_chars = "+++\ntitle = \"Zero\"\npaths = [\"a/\"]\nmax_chars = 0\n+++\n- x\n";
        assert!(MaintainerNote::parse("zero", zero_chars).is_err());

        // Boilerplate stopwords (`return`, `error`, `When`, `status`) must NOT score +12/+5.
        let stop_note = MaintainerNote::parse(
            "stop",
            "+++\ntitle = \"Stop\"\npaths = [\"drivers/net/\"]\nmax_sections = 1\n+++\n## Ordering\nWhen return status error occurs, flush DMA.\n",
        )
        .unwrap();
        let only_stops = HashSet::from([
            "return".to_string(),
            "error".to_string(),
            "status".to_string(),
            "When".to_string(),
        ]);
        assert!(
            slice_note_body_for_patch(&stop_note, &[], &only_stops, &only_stops).is_none(),
            "stopwords alone must not trigger a sliced section"
        );
    }

    /// Reads every maintainer note shipped under `projects/*/prompts/`.
    fn shipped_maintainer_notes() -> Vec<(std::path::PathBuf, String)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("projects");
        let mut notes = Vec::new();
        for project in std::fs::read_dir(&root).unwrap().flatten() {
            let dir = project.path().join("prompts").join(MAINTAINER_NOTES_RELDIR);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let text = std::fs::read_to_string(&path).unwrap();
                notes.push((path, text));
            }
        }
        notes
    }

    #[test]
    fn test_shipped_maintainer_notes_parse() {
        for (path, text) in shipped_maintainer_notes() {
            let name = path.file_stem().unwrap().to_string_lossy().to_string();
            MaintainerNote::parse(&name, &text)
                .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
        }
    }

    /// Priority words that rank an issue outside the Low, Medium, High and
    /// Critical levels Sashiko reports.
    const NON_SEVERITY_RANK_WORDS: &[&str] = &[
        "nit",
        "nits",
        "blocker",
        "blockers",
        "showstopper",
        "p0",
        "p1",
        "p2",
        "p3",
    ];

    /// Returns the non-severity priority words used in `text`. Words inside
    /// double quotes are mentions rather than rankings (the notes policy
    /// lists them as examples) and are skipped.
    fn non_severity_rank_words(text: &str) -> Vec<String> {
        let unquoted: Vec<&str> = text.split('"').step_by(2).collect();
        unquoted
            .join(" ")
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| NON_SEVERITY_RANK_WORDS.contains(&w.to_ascii_lowercase().as_str()))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn test_non_severity_rank_words() {
        assert_eq!(
            non_severity_rank_words("A missing #[inline] is a nit; P1 at most."),
            vec!["nit", "P1"]
        );
        assert!(non_severity_rank_words("Report it as Low. Do not nitpick.").is_empty());
        assert!(non_severity_rank_words("Avoid terms such as \"nit\" or \"P0\".").is_empty());
    }

    #[test]
    fn test_shipped_maintainer_notes_use_severity_levels() {
        for (path, text) in shipped_maintainer_notes() {
            let words = non_severity_rank_words(&text);
            assert!(
                words.is_empty(),
                "{}: uses {words:?} to rank issues; use Low, Medium, High or \
                 Critical instead",
                path.display()
            );
        }
    }

    #[test]
    fn test_hierarchical_markdown_sections_inherit_parent_heading_and_bridges() {
        let raw = concat!(
            "+++\n",
            "title = \"Crypto Registers\"\n",
            "paths = [\"drivers/crypto/\"]\n",
            "max_sections = 1\n",
            "+++\n",
            "## PE_CONFIG Register (0x0100)\n",
            "<!-- bridge: file=eip93-regs.h sym=EIP93_PE_CONFIG -->\n",
            "\n",
            "### Bit Fields\n",
            "<!-- bridge: sym=EIP93_PE_CONFIG sym=RST_RING -->\n",
            "- BIT(1) resets the ring.\n",
            "\n",
            "### Reset Sequence\n",
            "- Set and clear bit 1.\n",
            "\n",
            "## PE_STATUS Register\n",
            "Intro summary line.\n",
            "### Flags\n",
            "- BIT(0) reports idle.\n",
        );
        let note = MaintainerNote::parse("crypto", raw).unwrap();
        let (_, secs) = split_note_sections(&note.body);
        assert_eq!(secs.len(), 4);
        assert_eq!(
            secs[0].heading,
            "### PE_CONFIG Register (0x0100) > Bit Fields"
        );
        assert_eq!(secs[0].bridge_files, vec!["eip93-regs.h"]);
        assert_eq!(secs[0].bridge_symbols, vec!["EIP93_PE_CONFIG", "RST_RING"]);
        assert_eq!(
            secs[1].heading,
            "### PE_CONFIG Register (0x0100) > Reset Sequence"
        );
        assert_eq!(secs[1].bridge_files, vec!["eip93-regs.h"]);
        assert_eq!(secs[1].bridge_symbols, vec!["EIP93_PE_CONFIG"]);
        assert_eq!(secs[2].heading, "## PE_STATUS Register");
        assert!(secs[2].body.contains("Intro summary line."));
        assert_eq!(secs[3].heading, "### PE_STATUS Register > Flags");
        assert!(secs[3].bridge_files.is_empty());

        // Slicing with max_sections=1 selects a concrete child subsection with rules
        // instead of wasting the slot on an empty-body parent ## heading.
        let files = vec!["drivers/crypto/inside-secure/eip93/eip93-regs.h".to_string()];
        let diff_ids = HashSet::from(["EIP93_PE_CONFIG".to_string()]);
        let sliced = slice_note_body_for_patch(&note, &files, &diff_ids, &HashSet::new()).unwrap();
        assert!(sliced.contains("### PE_CONFIG Register (0x0100) > Bit Fields"));
        assert!(sliced.contains("BIT(1) resets the ring."));
    }

    #[test]
    fn test_slice_max_chars_budget_and_bullet_category_splitting() {
        // When only max_chars is set, max_sections defaults to 2; oversized runner-up
        // sections are skipped in favor of a smaller matching section that fits.
        let filler = "padding ".repeat(40);
        let raw = format!(
            "+++\ntitle = \"Budget\"\npaths = [\"drivers/net/\"]\nmax_chars = 160\n+++\n\
             ## Alpha Ring\nReset ring_ctrl twice.\n\n\
             ## Beta Oversized\nReset ring_ctrl with {filler}\n\n\
             ## Gamma Short\nFlush ring_ctrl.\n"
        );
        let note = MaintainerNote::parse("budget", &raw).unwrap();
        let files = vec!["drivers/net/foo.c".to_string()];
        let diff_ids = HashSet::from([
            "alpha".to_string(),
            "beta".to_string(),
            "ring_ctrl".to_string(),
        ]);
        let (sliced, headings) =
            slice_note_with_headings(&note, &files, &diff_ids, &HashSet::new()).unwrap();
        assert_eq!(headings, vec!["## Alpha Ring", "## Gamma Short"]);
        assert!(!sliced.contains("## Beta Oversized"));

        // Bullet-only notes without ##/### headings fall back to top-level category splitting.
        let bullet_raw = concat!(
            "+++\n",
            "title = \"Bullets\"\n",
            "paths = [\"drivers/net/\"]\n",
            "max_sections = 1\n",
            "+++\n",
            "- Locking:\n",
            "  - Hold tx_queue_lock during napi_poll.\n",
            "- DMA:\n",
            "  - Always sync dma_map_single buffers.\n",
        );
        let bullet_note = MaintainerNote::parse("bullets", bullet_raw).unwrap();
        let (_, bsecs) = split_note_sections(&bullet_note.body);
        assert_eq!(bsecs.len(), 2);
        assert_eq!(bsecs[0].heading, "- Locking:");
        assert_eq!(bsecs[1].heading, "- DMA:");
        let dma_ids = HashSet::from(["dma_map_single".to_string()]);
        let dma_slice =
            slice_note_body_for_patch(&bullet_note, &files, &dma_ids, &HashSet::new()).unwrap();
        assert!(dma_slice.contains("- DMA:"));
        assert!(!dma_slice.contains("- Locking:"));
    }
}
