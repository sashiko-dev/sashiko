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
use crate::toolbox::utils::{format_git_grep_output, validate_path};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};

/// Adds `-c grep.threads=1` before the `grep` subcommand.
///
/// Git defaults `grep.threads` to the host CPU count (e.g. 32 threads per
/// `git grep`), which causes heavy scheduler thrashing and RSS spikes when
/// multiple review workers or batched tool calls run `git grep` concurrently.
/// Fixing `grep.threads=1` keeps each `git grep` invocation to a single worker
/// thread so cross-call concurrency maps cleanly 1:1 to CPU cores.
pub fn apply_grep_threads(cmd: &mut tokio::process::Command) {
    cmd.args(["-c", "grep.threads=1"]);
}

/// Returns `true` when `pattern` contains no regex metacharacters, so fixed-string
/// matching (`-F`) produces results identical to PCRE2 (`-P`) or ERE (`-E`)
/// without regex compilation overhead.
pub fn is_plain_literal(pattern: &str) -> bool {
    !pattern.contains([
        '\\', '^', '$', '.', '|', '?', '*', '+', '(', ')', '[', ']', '{', '}', '\n', '\r', '\0',
    ])
}

/// Searches repository trees via `git grep <revision>`.
///
/// Intentionally searches `<revision>` rather than the checked-out working tree:
/// fast-path baseline reviews skip working-tree checkout (`--no-checkout`),
/// multi-patch reviews share one worktree directory via `virtual_head`, and
/// commit-only semantics ignore uncommitted edits or `local_exec` artifacts.
pub struct GitGrepTool;

#[async_trait]
impl LlmTool<SashikoToolContext> for GitGrepTool {
    fn name(&self) -> &'static str {
        "git_grep"
    }

    fn cache_policy(&self) -> CachePolicy<SashikoToolContext> {
        CachePolicy::BY_REVISION
    }

    fn description(&self) -> &'static str {
        "Search for a pattern in files using git grep at a specific Git revision. Returns matching lines with context."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "revision": { "type": "string", "description": "Git commit SHA or reference to search at." },
                "pattern": { "type": "string", "description": "Regex or literal pattern to search." },
                "path": { "type": "string", "description": "Relative paths or pathspecs to restrict search (optional). Highly recommended to scope to the modified subsystem directory (e.g. 'net/mptcp/') to avoid extremely expensive tree-wide searches." },
                "context_lines": { "type": "integer", "description": "Context lines to show. Default: 0." },
                "function_context": { "type": "boolean", "description": "If true, show the entire enclosing function or block for each match (-W). Eliminates follow-up file reads when inspecting callers. Default: false." },
                "count_only": { "type": "boolean", "description": "If true, returns file names and match counts only. Recommended for cheap broad searches." },
                "is_literal": { "type": "boolean", "description": "If true, treats pattern as literal fixed string rather than PCRE regex." }
            },
            "required": ["revision", "pattern"]
        })
    }

    fn normalize_args(&self, args: &Value) -> Value {
        let mut normalized = args.clone();
        if let Some(obj) = normalized.as_object_mut() {
            if !obj.contains_key("path") {
                obj.insert("path".to_string(), Value::Null);
            }
            if obj.get("context_lines").is_none_or(Value::is_null) {
                obj.insert("context_lines".to_string(), json!(0));
            }
            if obj.get("function_context").is_none_or(Value::is_null) {
                obj.insert("function_context".to_string(), json!(false));
            }
            if obj.get("count_only").is_none_or(Value::is_null) {
                obj.insert("count_only".to_string(), json!(false));
            }
            if obj.get("is_literal").is_none_or(Value::is_null) {
                obj.insert("is_literal".to_string(), json!(false));
            }
        }
        normalized
    }

    async fn call(&self, args: Value, context: &SashikoToolContext) -> Result<Value> {
        let revision_raw = args["revision"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing revision"))?;
        let revision_virt = context.virtualize_ref(revision_raw);
        let revision = revision_virt.as_str();
        let pattern = args["pattern"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing pattern"))?;
        let path_str = args["path"].as_str();
        let context_lines = args["context_lines"].as_u64().unwrap_or(0) as usize;
        let function_context = args["function_context"].as_bool().unwrap_or(false);
        let count_only = args["count_only"].as_bool().unwrap_or(false);
        let is_literal = args["is_literal"].as_bool().unwrap_or(false);

        if revision.starts_with('-') {
            return Err(anyhow!("Invalid revision: {}", revision));
        }

        let mut cmd = crate::git_cmd::in_dir_async(&context.worktree_path);
        apply_grep_threads(&mut cmd);
        cmd.arg("grep");

        if count_only {
            cmd.arg("-c");
        } else if function_context {
            cmd.arg("-n").arg("-I").arg("-W");
            if context_lines > 0 {
                cmd.arg(format!("-C{}", context_lines));
            }
        } else {
            cmd.arg("-n").arg("-I").arg(format!("-C{}", context_lines));
        }

        if is_literal || is_plain_literal(pattern) {
            cmd.arg("-F");
        } else {
            cmd.arg("-P");
        }

        cmd.arg("-e").arg(pattern).arg(revision);

        if let Some(p) = path_str
            && p != "."
            && !p.is_empty()
        {
            cmd.arg("--");
            for pathspec in p.split_whitespace() {
                if pathspec.starts_with('-') {
                    return Err(anyhow!("Invalid path parameter: {}", pathspec));
                }
                if pathspec != "." {
                    validate_path(pathspec, &context.worktree_path)?;
                }
                cmd.arg(pathspec);
            }
        }

        let output = capped_output(&mut cmd).await?;
        if !output.is_usable() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if output.status.code() == Some(1) && stderr.is_empty() {
                return Ok(Value::String("No matches found.".to_string()));
            }
            return Err(anyhow!("git grep failed: {}", stderr));
        }

        let content = String::from_utf8_lossy(&output.stdout).to_string();
        let formatted = if count_only {
            let prefix = format!("{}:", revision);
            content
                .lines()
                .map(|line| {
                    if line.starts_with(&prefix) {
                        &line[prefix.len()..]
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let active_files = context.active_patch_files.read().unwrap();
            format_git_grep_output(&content, revision, &active_files)
        };

        let res = Truncator::truncate_sequential(&formatted, 10_000);
        let mut out = res.content;
        if res.truncated {
            out.push_str(
                "\n[Truncated: grep matches exceeded token budget. Narrow your search with path or a more specific pattern.]",
            );
        }

        Ok(Value::String(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};

    fn init_test_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = crate::git_cmd::in_dir(dir.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init"]);
        run_git(&["config", "user.name", "Test User"]);
        run_git(&["config", "user.email", "test@example.com"]);
        std::fs::write(
            dir.path().join("code.c"),
            "int literal_sym = dev->lock;\nint regex_target = ab;\nint bracket_arr[0];\n",
        )
        .unwrap();
        run_git(&["add", "code.c"]);
        run_git(&["commit", "-m", "Initial commit"]);
        dir
    }

    fn make_context(path: std::path::PathBuf) -> SashikoToolContext {
        SashikoToolContext {
            worktree_path: path,
            active_patch_files: RwLock::new(Vec::new()),
            active_patch_identifiers: RwLock::new(std::collections::HashSet::new()),
            virtual_head: RwLock::new(None),
            spec_corpus: None,
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    #[test]
    fn test_is_plain_literal() {
        assert!(is_plain_literal("folio_lock"));
        assert!(is_plain_literal("dev->lock"));
        assert!(is_plain_literal("#include <linux/mm>"));
        assert!(is_plain_literal("-ETIMEDOUT"));
        assert!(is_plain_literal("a_b-c/d:e=1"));
        // `.` is a wildcard in PCRE2/ERE so filenames keep regex matching unless is_literal=true.
        assert!(!is_plain_literal("#include <linux/mm.h>"));

        for meta in [
            "a\\b", "^start", "end$", "a.b", "a|b", "a?b", "a*b", "a+b", "(a)", "a[0]", "a{1}",
            "a\nb", "a\rb", "a\0b",
        ] {
            assert!(!is_plain_literal(meta), "expected regex for {meta:?}");
        }
    }

    #[tokio::test]
    async fn test_git_grep_auto_fixed_string_vs_regex() {
        let repo = init_test_repo();
        let ctx = make_context(repo.path().to_path_buf());

        // Plain identifier/pointer literal uses -F and matches cleanly.
        let lit = GitGrepTool
            .call(json!({"revision": "HEAD", "pattern": "dev->lock"}), &ctx)
            .await
            .unwrap();
        assert!(lit.as_str().unwrap().contains("literal_sym"));

        // Pattern with '+' metacharacter still runs with -P when is_literal=false.
        let regex_match = GitGrepTool
            .call(json!({"revision": "HEAD", "pattern": "a+b"}), &ctx)
            .await
            .unwrap();
        assert!(regex_match.as_str().unwrap().contains("regex_target"));

        // Explicit is_literal=true forces -F even when metacharacters are present.
        let escaped_match = GitGrepTool
            .call(
                json!({"revision": "HEAD", "pattern": "bracket_arr[0]", "is_literal": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(escaped_match.as_str().unwrap().contains("bracket_arr[0]"));
    }
}
