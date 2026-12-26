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

use crate::ai::truncator::Truncator;
use crate::toolbox::SashikoToolContext;
use crate::toolbox::command::capped_output;
use crate::toolbox::framework::{CachePolicy, LlmTool};
use crate::toolbox::utils::validate_path;
use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;

pub struct GitLogTool;

struct LineRangeSpec {
    path: String,
    flag: String,
}

fn parse_paths(args: &Value, worktree: &Path) -> Result<Vec<String>> {
    let Some(paths_val) = args.get("paths") else {
        return Ok(Vec::new());
    };
    if paths_val.is_null() {
        return Ok(Vec::new());
    }
    let arr = paths_val
        .as_array()
        .ok_or_else(|| anyhow!("Invalid paths parameter: expected array of strings"))?;
    let canonical_worktree = worktree
        .canonicalize()
        .context("Failed to canonicalize worktree directory")?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let p = entry
            .as_str()
            .ok_or_else(|| anyhow!("Invalid path entry: expected string"))?;
        if p.is_empty() || p == "." {
            continue;
        }
        if p.starts_with('-') || p.starts_with(':') {
            return Err(anyhow!(
                "Invalid path parameter '{}': options and git pathspec magic are not allowed",
                p
            ));
        }
        if validate_path(p, worktree)? == canonical_worktree {
            continue;
        }
        out.push(p.to_string());
    }
    Ok(out)
}

fn parse_line_range(args: &Value, worktree: &Path) -> Result<Option<LineRangeSpec>> {
    let Some(lr) = args.get("line_range") else {
        return Ok(None);
    };
    if lr.is_null() {
        return Ok(None);
    }
    let obj = lr
        .as_object()
        .ok_or_else(|| anyhow!("Invalid line_range: expected object"))?;
    let path = obj
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("line_range requires a non-empty path"))?;
    if path.starts_with('-') || path.starts_with(':') {
        return Err(anyhow!(
            "Invalid line_range path '{}': options and git pathspec magic are not allowed",
            path
        ));
    }
    validate_path(path, worktree)?;

    let start = obj.get("start_line").and_then(|v| v.as_u64());
    let end = obj.get("end_line").and_then(|v| v.as_u64());
    let symbol = obj
        .get("symbol")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    let flag = match (start, end, symbol) {
        (Some(s), Some(e), None) => {
            ensure!(
                s >= 1 && s <= e,
                "Invalid line_range: start_line ({s}) must be >= 1 and <= end_line ({e})"
            );
            format!("-L{s},{e}:{path}")
        }
        (None, None, Some(sym)) => {
            ensure!(
                sym.len() <= 256 && sym.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "Invalid line_range symbol '{sym}': only ASCII identifier characters [A-Za-z0-9_] are allowed"
            );
            format!("-L:{sym}:{path}")
        }
        (Some(_), Some(_), Some(_)) | (Some(_), None, Some(_)) | (None, Some(_), Some(_)) => {
            return Err(anyhow!(
                "line_range cannot specify both start_line/end_line and symbol"
            ));
        }
        _ => {
            return Err(anyhow!(
                "line_range requires either both start_line and end_line, or symbol"
            ));
        }
    };

    Ok(Some(LineRangeSpec {
        path: path.to_string(),
        flag,
    }))
}

fn parse_pickaxe_flag(args: &Value) -> Result<Option<String>> {
    let pickaxe_regex = args["pickaxe_regex"].as_bool().unwrap_or(false);
    let Some(raw) = args.get("pickaxe").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    ensure!(
        !raw.contains('\0') && raw.len() <= 1024,
        "Invalid pickaxe string"
    );
    let prefix = if pickaxe_regex { "-G" } else { "-S" };
    // Attached flag form prevents a leading dash in raw from being parsed as a git option.
    Ok(Some(format!("{prefix}{raw}")))
}

/// Maximum commit count permitted for an unscoped `git log -S`/`-G` pickaxe
/// query when neither `paths` nor `line_range` is provided.
///
/// Without a pathspec or a tight revision window, `-S`/`-G` diffs every tree
/// across full kernel history (1.4M+ commits), pinning a CPU core and consuming
/// gigabytes of RSS. When both a path scope and a small revision window are
/// absent, return an actionable error showing how to scope the search.
const UNSCOPED_PICKAXE_MAX_COMMITS: usize = 500;

fn is_concrete_pickaxe_path(path: &str) -> bool {
    !path.is_empty() && !path.starts_with(':') && !path.contains(['*', '?', '['])
}

fn unscoped_pickaxe_error(range: &str, max_commits: usize) -> anyhow::Error {
    anyhow!(
        "git_log pickaxe (-S/-G) without concrete 'paths' or 'line_range' is limited to {max_commits} \
         commits, and range '{range}' is broader or unbounded. To keep searches fast, pass concrete \
         non-wildcard 'paths' (e.g. ['drivers/net/']) or 'line_range' to search deeper history, or \
         narrow 'range' to an explicit SHA range of at most {max_commits} commits."
    )
}

async fn ensure_pickaxe_scoped(
    worktree_path: &Path,
    range: &str,
    max_commits: usize,
) -> Result<()> {
    if max_commits == 0
        || range.contains(":/")
        || range.contains("^{/")
        || range.chars().any(char::is_whitespace)
    {
        return Err(unscoped_pickaxe_error(range, max_commits));
    }

    let cap = max_commits.saturating_add(1).to_string();
    let mut cmd = crate::git_cmd::in_dir_async(worktree_path);
    cmd.args([
        "-c",
        "core.commitGraph=true",
        "rev-list",
        "--count",
        "--max-count",
        &cap,
        "--end-of-options",
        range,
        "--",
    ]);
    let output = match capped_output(&mut cmd).await {
        Ok(out) => out,
        Err(e)
            if e.downcast_ref::<crate::toolbox::command::TimedOut>()
                .is_some() =>
        {
            return Err(unscoped_pickaxe_error(range, max_commits));
        }
        Err(e) => return Err(e),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "Invalid revision range '{range}' for git_log pickaxe: {stderr}"
        ));
    }

    let count = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<usize>()
        .unwrap_or(usize::MAX);
    if count > max_commits {
        return Err(unscoped_pickaxe_error(range, max_commits));
    }
    Ok(())
}

async fn execute_git_log(
    args: Value,
    context: &SashikoToolContext,
    pickaxe_window: usize,
) -> Result<Value> {
    let range_raw = args["range"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing range"))?;
    let range_virt = context.virtualize_ref(range_raw);
    let range = range_virt.as_str();
    if range.is_empty() || range.starts_with('-') {
        return Err(anyhow!("Invalid range"));
    }

    let limit = args["limit"].as_u64().unwrap_or(10).min(100) as usize;
    let oneline = args["oneline"].as_bool().unwrap_or(false);
    let mut paths = parse_paths(&args, &context.worktree_path)?;
    let line_range = parse_line_range(&args, &context.worktree_path)?;
    let pickaxe_flag = parse_pickaxe_flag(&args)?;

    if let Some(ref lr) = line_range {
        if paths.iter().all(|p| p == &lr.path) {
            // Git forbids combining -L with pathspecs; omit redundant matching pathspec.
            paths.clear();
        } else {
            return Err(anyhow!(
                "line_range already scopes git_log to '{}'; omit paths or pass only that path",
                lr.path
            ));
        }
    }

    let has_concrete_path_scope =
        !paths.is_empty() && paths.iter().all(|p| is_concrete_pickaxe_path(p));
    if pickaxe_flag.is_some() && !has_concrete_path_scope && line_range.is_none() {
        ensure_pickaxe_scoped(&context.worktree_path, range, pickaxe_window).await?;
    }

    let limit_str = limit.to_string();
    let mut cmd = crate::git_cmd::in_dir_async(&context.worktree_path);
    cmd.args(["-c", "core.commitGraph=true", "log", "-n", &limit_str]);
    if oneline {
        // A short hash may become ambiguous or name a moving ref. Give
        // callers a stable object ID for follow-up lookups.
        cmd.args(["--oneline", "--no-abbrev-commit"]);
    }
    if let Some(ref lr) = line_range {
        cmd.arg(&lr.flag);
    }
    if let Some(ref pf) = pickaxe_flag {
        cmd.arg(pf);
    }
    cmd.arg(range);
    if line_range.is_none() {
        // Keep range before `--` so non-revisions such as `.` cannot act as pathspecs.
        cmd.arg("--");
        if !paths.is_empty() {
            cmd.args(&paths);
        }
    }
    cmd.kill_on_drop(true);

    let output = capped_output(&mut cmd).await?;
    if !output.is_usable() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!("git log failed: {}", stderr));
    }

    let raw_stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if raw_stdout.trim().is_empty() {
        return Ok(Value::String("No commits found.".to_string()));
    }

    let res = Truncator::truncate_sequential(&raw_stdout, 10_000);
    let mut out = res.content;
    if res.truncated {
        out.push_str(
            "\n[Truncated: log output exceeded token budget. Use a smaller commit range or set a lower limit.]",
        );
    }

    Ok(Value::String(out))
}

#[async_trait]
impl LlmTool<SashikoToolContext> for GitLogTool {
    fn name(&self) -> &'static str {
        "git_log"
    }

    fn cache_policy(&self) -> CachePolicy<SashikoToolContext> {
        CachePolicy::SharedIf(|ctx, args| {
            let Some(range) = args["range"].as_str() else {
                return false;
            };
            let range = ctx.virtualize_ref(range);
            range
                .split_once("...")
                .or_else(|| range.split_once(".."))
                .map_or_else(
                    || super::pinned_revision(&range),
                    |(base, end)| super::pinned_revision(base) && super::pinned_revision(end),
                )
        })
    }

    fn description(&self) -> &'static str {
        "Show commit logs in a revision range, optionally scoped by file paths, line/function evolution (-L), or pickaxe string/regex (-S/-G)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "range": { "type": "string", "description": "The commit range or reference to view logs for (e.g., '<Baseline SHA>..HEAD' with the Baseline SHA given in the prompt, or 'HEAD')." },
                "limit": { "type": "integer", "description": "Limit the number of commits returned (defaults to 10, max 100)." },
                "paths": {
                    "type": "array",
                    "description": "Optional relative file or directory paths to filter commits (e.g., ['mm/vmscan.c']).",
                    "items": { "type": "string" }
                },
                "line_range": {
                    "type": "object",
                    "description": "Trace the evolution of a line range or top-level C function in a single file (git log -L). Cannot be combined with other paths.",
                    "properties": {
                        "path": { "type": "string", "description": "Relative file path to trace." },
                        "start_line": { "type": "integer", "description": "1-based start line (use with end_line)." },
                        "end_line": { "type": "integer", "description": "1-based end line (use with start_line)." },
                        "symbol": { "type": "string", "description": "Top-level C function identifier to trace via -L:<symbol>:<path> (prefer start_line/end_line for indented methods or macros)." }
                    },
                    "required": ["path"]
                },
                "pickaxe": { "type": "string", "description": "Filter commits that add/remove occurrences of this string (-S) or match this diff regex (-G when pickaxe_regex is true). Requires 'paths' or 'line_range', or a 'range' spanning at most 500 commits." },
                "pickaxe_regex": { "type": "boolean", "description": "If true, treat pickaxe as a diff regex (-G) instead of a literal count search (-S). Default: false." },
                "oneline": { "type": "boolean", "description": "If true, format commit headers concisely with --oneline. Default: false." }
            },
            "required": ["range"]
        })
    }

    fn normalize_args(&self, args: &Value) -> Value {
        let mut normalized = args.clone();
        if let Some(obj) = normalized.as_object_mut() {
            if obj.get("limit").is_none_or(Value::is_null) {
                obj.insert("limit".to_string(), json!(10));
            }
            let empty_paths = obj
                .get("paths")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty);
            if !obj.contains_key("paths") || empty_paths {
                obj.insert("paths".to_string(), Value::Null);
            }
            if let Some(lr_obj) = obj.get_mut("line_range").and_then(Value::as_object_mut) {
                for key in ["start_line", "end_line", "symbol"] {
                    if !lr_obj.contains_key(key) {
                        lr_obj.insert(key.to_string(), Value::Null);
                    }
                }
            } else if !obj.contains_key("line_range") {
                obj.insert("line_range".to_string(), Value::Null);
            }
            let empty_pickaxe = obj
                .get("pickaxe")
                .and_then(Value::as_str)
                .is_some_and(str::is_empty);
            if !obj.contains_key("pickaxe") || empty_pickaxe {
                obj.insert("pickaxe".to_string(), Value::Null);
            }
            if obj.get("pickaxe_regex").is_none_or(Value::is_null) {
                obj.insert("pickaxe_regex".to_string(), json!(false));
            }
            if obj.get("oneline").is_none_or(Value::is_null) {
                obj.insert("oneline".to_string(), json!(false));
            }
        }
        normalized
    }

    async fn call(&self, args: Value, context: &SashikoToolContext) -> Result<Value> {
        execute_git_log(args, context, UNSCOPED_PICKAXE_MAX_COMMITS).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};

    fn make_context(path: &Path) -> SashikoToolContext {
        SashikoToolContext {
            worktree_path: path.to_path_buf(),
            active_patch_files: RwLock::new(Vec::new()),
            active_patch_identifiers: RwLock::new(std::collections::HashSet::new()),
            virtual_head: RwLock::new(None),
            spec_corpus: None,
            cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    async fn setup_six_commit_repo(dir: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
        ] {
            let out = crate::git_cmd::in_dir_async(dir)
                .args(&args)
                .output()
                .await
                .unwrap();
            assert!(out.status.success());
        }

        for i in 1..=6 {
            let symbol = if i == 1 {
                "ANCIENT_TOKEN_1"
            } else if i == 5 {
                "RECENT_TOKEN_5"
            } else {
                "FILLER"
            };
            std::fs::write(dir.join("code.c"), format!("/* {symbol} step {i} */\n")).unwrap();
            assert!(
                crate::git_cmd::in_dir_async(dir)
                    .args(["add", "code.c"])
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
            );
            assert!(
                crate::git_cmd::in_dir_async(dir)
                    .args([
                        "commit",
                        "--no-gpg-sign",
                        "-q",
                        "-m",
                        &format!("commit {i}")
                    ])
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success()
            );
        }
    }

    #[tokio::test]
    async fn pickaxe_requires_path_scope_or_bounded_window() {
        let temp = tempfile::tempdir().unwrap();
        setup_six_commit_repo(temp.path()).await;
        let ctx = make_context(temp.path());

        // Unbounded single-ref history exceeding window returns an actionable error.
        let err = execute_git_log(
            json!({"range": "HEAD", "pickaxe": "ANCIENT_TOKEN_1", "oneline": true}),
            &ctx,
            3,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("paths"), "{err}");
        assert!(err.contains("line_range"), "{err}");
        assert!(err.contains("3 commits"), "{err}");
        assert!(!err.contains("HEAD~200..HEAD"), "{err}");

        // Wide explicit A..B range without paths also returns an actionable error.
        let wide_err = execute_git_log(
            json!({
                "range": "HEAD~5..HEAD",
                "pickaxe": "FILLER",
                "oneline": true
            }),
            &ctx,
            3,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(wide_err.contains("paths"), "{wide_err}");
        assert!(wide_err.contains("3 commits"), "{wide_err}");

        // Root-equivalent paths such as ".", "./", and "./." do not satisfy scoping.
        for root_path in [".", "./", "./."] {
            let dot_err = execute_git_log(
                json!({
                    "range": "HEAD",
                    "pickaxe": "ANCIENT_TOKEN_1",
                    "paths": [root_path]
                }),
                &ctx,
                3,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(dot_err.contains("paths"), "{root_path}: {dot_err}");
        }

        // Git pathspec magic is rejected outright and cannot bypass scoping.
        for magic in [":/", ":(top)", ":(glob)**", ":!code.c", ":^code.c"] {
            let magic_err = execute_git_log(
                json!({
                    "range": "HEAD",
                    "pickaxe": "ANCIENT_TOKEN_1",
                    "paths": [magic]
                }),
                &ctx,
                3,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(magic_err.contains("pathspec magic"), "{magic}: {magic_err}");
        }

        // Wildcard pathspecs cannot bypass pickaxe scoping across wide ranges,
        // including when paired with a concrete path.
        for wildcard_paths in [
            vec!["*"],
            vec!["**"],
            vec!["*.c"],
            vec!["?"],
            vec!["[a-z]*"],
            vec!["*", "code.c"],
        ] {
            let wild_err = execute_git_log(
                json!({
                    "range": "HEAD",
                    "pickaxe": "ANCIENT_TOKEN_1",
                    "paths": wildcard_paths
                }),
                &ctx,
                3,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(wild_err.contains("paths"), "{wild_err}");
        }

        // Wildcards are still allowed when paired with a bounded commit window.
        let bounded_wild = execute_git_log(
            json!({
                "range": "HEAD~3..HEAD",
                "pickaxe": "RECENT_TOKEN_5",
                "paths": ["*.c"],
                "oneline": true
            }),
            &ctx,
            3,
        )
        .await
        .unwrap();
        assert!(bounded_wild.as_str().unwrap().contains("commit 5"));

        // Worktree path passed as range (".") must fail closed instead of scanning implicit HEAD.
        let dot_range_err = execute_git_log(
            json!({
                "range": ".",
                "pickaxe": "ANCIENT_TOKEN_1"
            }),
            &ctx,
            3,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            dot_range_err.contains("Invalid revision range"),
            "{dot_range_err}"
        );

        // Bounded revision window within the limit succeeds without paths.
        let bounded_hit = execute_git_log(
            json!({"range": "HEAD~3..HEAD", "pickaxe": "RECENT_TOKEN_5", "oneline": true}),
            &ctx,
            3,
        )
        .await
        .unwrap();
        assert!(bounded_hit.as_str().unwrap().contains("commit 5"));

        // Passing paths allows searching full history.
        let path_hit = execute_git_log(
            json!({
                "range": "HEAD",
                "pickaxe": "ANCIENT_TOKEN_1",
                "paths": ["code.c"],
                "oneline": true
            }),
            &ctx,
            3,
        )
        .await
        .unwrap();
        assert!(path_hit.as_str().unwrap().contains("commit 1"));

        // Passing line_range also scopes history search cleanly.
        let lr_hit = execute_git_log(
            json!({
                "range": "HEAD",
                "pickaxe": "ANCIENT_TOKEN_1",
                "line_range": { "path": "code.c", "start_line": 1, "end_line": 1 },
                "oneline": true
            }),
            &ctx,
            3,
        )
        .await
        .unwrap();
        assert!(lr_hit.as_str().unwrap().contains("commit 1"));

        // Repositories smaller than UNSCOPED_PICKAXE_MAX_COMMITS stay directly searchable.
        let small_repo_hit = GitLogTool
            .call(
                json!({"range": "HEAD", "pickaxe": "ANCIENT_TOKEN_1", "oneline": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(small_repo_hit.as_str().unwrap().contains("commit 1"));
    }
}
