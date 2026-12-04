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

//! A restricted build/compile tool for trusted local reviews.
//!
//! `ToolBox::new` never registers this tool. It is only available through
//! `ToolBox::new_with_local_exec`, which a local review constructs when the
//! operator opted in with `[review] local_exec = true` (or `--allow-local-exec`)
//! and the review runs against the operator's own checkout (`current_tree`).
//! The daemon cannot reach it (it never sets `current_tree` or a HEAD review)
//! and `Settings::validate_for_daemon` warns and ignores the flag there.
//!
//! # Security model (deliberately narrow)
//!
//! This is an allowlist, not a sandbox. Running `make`, `ninja`, or
//! `cargo build` executes the patch's own build recipes as the operator's
//! user, with the operator's filesystem and network. Reviewing an untrusted
//! patch with this enabled runs that patch's build scripts, which can read the
//! operator's home directory (SSH keys, cloud credentials, and other secrets)
//! and can exfiltrate what they print to the model provider. Whether the
//! reviewed tree is trusted is the operator's responsibility: the
//! off-by-default flag, `current_tree` and single-commit `HEAD` gates, daemon
//! rejection, and the repo-local settings strip are convenience guards, not a
//! security boundary.
//! It does not:
//!   - isolate filesystem or network access;
//!   - build the specific patch revision (it builds the checkout as-is).

use crate::toolbox::SashikoToolContext;
use crate::toolbox::command::capped_output_with_timeout_and_limit;
use crate::toolbox::framework::LlmTool;
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;

/// How many local_exec builds the process may run.
pub(crate) const MAX_LOCAL_EXEC_CALLS: usize = 4;

static LOCAL_EXEC_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Charge one build. Returns false once the budget is exhausted. Process-global
/// so retries that rebuild the ToolBox still share one budget.
fn consume_local_exec_budget() -> bool {
    LOCAL_EXEC_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < MAX_LOCAL_EXEC_CALLS
}

#[cfg(test)]
pub(crate) fn reset_local_exec_budget() {
    LOCAL_EXEC_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Keep the tail of `content` (build errors appear at the end) within a rough
/// `max_tokens` byte budget, marking when the head was dropped.
fn truncate_tail(content: &str, max_tokens: usize) -> String {
    let budget_bytes =
        max_tokens.saturating_mul(crate::ai::token_budget::TokenBudget::BYTES_PER_TOKEN);
    if content.len() <= budget_bytes {
        return content.to_string();
    }
    let mut start = content.len() - budget_bytes;
    while !content.is_char_boundary(start) {
        start += 1;
    }
    let tail = &content[start..];
    let tail = match tail.split_once('\n') {
        Some((_, rest)) if !rest.is_empty() => rest,
        _ => tail,
    };
    format!("[earlier output truncated]\n{}", tail)
}

pub struct LocalExecTool {
    commands: Vec<String>,
    timeout: Duration,
}

impl LocalExecTool {
    pub fn new(commands: Vec<String>, timeout_seconds: u64) -> Self {
        let commands: Vec<String> = {
            let mut seen = std::collections::HashSet::new();
            commands
                .into_iter()
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
                .filter(|c| seen.insert(c.clone()))
                .collect()
        };
        Self {
            commands,
            // Clamp to a documented range: 0 is raised to 1s and a very large
            // value is capped, so one run cannot occupy the review indefinitely.
            timeout: Duration::from_secs(timeout_seconds.clamp(1, 600)),
        }
    }
}

#[async_trait]
impl LlmTool<SashikoToolContext> for LocalExecTool {
    fn name(&self) -> &'static str {
        "local_exec"
    }

    fn description(&self) -> &'static str {
        "Run an allowlisted build/compile command in the review worktree. This is an allowlist, not a sandbox: the command runs as the operator but with a reduced environment (PATH/HOME/USER/LANG/LC_ALL/TERM only), so a patch\'s build script can read the operator\'s home directory and its secrets. Use only to verify a concrete premise you cannot establish by reading code, and quote the exact command and relevant output in the finding or dismissal."
    }

    fn normalize_args(&self, args: &Value) -> Value {
        let mut normalized = args.clone();
        if let Some(obj) = normalized.as_object_mut()
            && let Some(cmd) = obj.get("command").and_then(Value::as_str)
        {
            obj.insert("command".to_string(), Value::String(cmd.trim().to_string()));
        }
        normalized
    }

    fn parameters(&self) -> Value {
        // The allowlist is encoded as an enum so the model sees exactly which
        // commands it may run, instead of guessing and hitting rejections.
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Exact command to run in the review worktree. Only the listed commands are allowed, and only an exact match runs.",
                    "enum": self.commands.clone(),
                }
            },
            "required": ["command"]
        })
    }

    async fn call(&self, args: Value, context: &SashikoToolContext) -> Result<Value> {
        let command = args["command"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing command"))?
            .trim();
        if command.is_empty() {
            bail!("Empty command");
        }

        if !self.commands.iter().any(|allowed| allowed == command) {
            bail!("Command is not in the local_exec allowlist");
        }

        // Charge the per-process build budget only for accepted commands. It is
        // skipped under test so unrelated build tests cannot exhaust it; the
        // budget helper is unit-tested directly.
        #[cfg(not(test))]
        if !consume_local_exec_budget() {
            bail!(
                "local_exec call budget ({MAX_LOCAL_EXEC_CALLS} builds) exhausted for this review"
            );
        }

        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(&context.worktree_path);

        // Do not leak the operator's provider keys or SASHIKO_* overrides into
        // patch-controlled build scripts; restore only what a build needs.
        cmd.env_clear();
        for var in ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM"] {
            if let Ok(val) = std::env::var(var) {
                cmd.env(var, val);
            }
        }

        // Keep the tail within the shared tool output bound; the head is
        // dropped with a marker, so the model still sees the error tail.
        let output = match capped_output_with_timeout_and_limit(
            &mut cmd,
            self.timeout,
            crate::toolbox::command::MAX_CAPTURED_STDOUT,
            true,
            true,
        )
        .await
        {
            Ok(output) => output,
            Err(err)
                if err
                    .downcast_ref::<crate::toolbox::command::TimedOut>()
                    .is_some() =>
            {
                // Surface the timeout as a result the model can report, not a
                // bare tool error that discards the fact the build ran at all.
                return Ok(json!({
                    "exit_code": Value::Null,
                    "stdout": "",
                    "stderr": "",
                    "stdout_capped": false,
                    "timed_out": true,
                    "built_tree": "checked-out working tree (not the pinned commit)",
                    "env": "reduced to PATH/HOME/USER/LANG/LC_ALL/TERM",
                }));
            }
            Err(err) => return Err(err),
        };

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        // Build errors appear at the tail, so keep the tail of both streams
        // (with a marker when the head was dropped) instead of the head.
        let stdout_tail = truncate_tail(&stdout, 10_000);
        let stderr_tail = truncate_tail(&stderr, 4_000);

        Ok(json!({
            "exit_code": output.status.code(),
            "stdout": stdout_tail,
            "stderr": stderr_tail,
            "stdout_capped": output.stdout_capped,
            "timed_out": output.timed_out,
            "built_tree": "checked-out working tree (not the pinned commit)",
            "env": "reduced to PATH/HOME/USER/LANG/LC_ALL/TERM",
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toolbox::SashikoToolContext;
    use std::sync::{Arc, RwLock};

    fn ctx() -> SashikoToolContext {
        SashikoToolContext {
            worktree_path: std::env::temp_dir(),
            active_patch_files: RwLock::new(Vec::new()),
            virtual_head: RwLock::new(None),
            cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    #[tokio::test]
    async fn runs_an_allowlisted_command() {
        let tool = LocalExecTool::new(vec!["printf allowed".to_string()], 30);
        let out = tool
            .call(json!({"command": "printf allowed"}), &ctx())
            .await
            .expect("allowlisted command should run");
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "allowed");
    }

    #[tokio::test]
    async fn rejects_a_command_not_in_the_allowlist() {
        let tool = LocalExecTool::new(vec!["printf allowed".to_string()], 30);
        let err = tool
            .call(json!({"command": "id"}), &ctx())
            .await
            .expect_err("non-allowlisted command must be rejected");
        assert!(err.to_string().contains("allowlist"), "{err:#}");
    }

    #[tokio::test]
    async fn rejects_an_empty_command() {
        let tool = LocalExecTool::new(vec!["printf allowed".to_string()], 30);
        let err = tool
            .call(json!({"command": "  "}), &ctx())
            .await
            .expect_err("empty command must be rejected");
        assert!(err.to_string().contains("Empty"), "{err:#}");
    }

    #[tokio::test]
    async fn parameters_exposes_the_allowlist_as_an_enum() {
        let tool = LocalExecTool::new(vec!["make -j8".to_string(), "cargo build".to_string()], 30);
        let params = tool.parameters();
        assert_eq!(
            params["properties"]["command"]["enum"],
            json!(["make -j8", "cargo build"])
        );
    }

    #[tokio::test]
    async fn reports_nonzero_exit_and_stderr() {
        let tool = LocalExecTool::new(vec!["sh -c 'echo boom >&2; exit 3'".to_string()], 30);
        let out = tool
            .call(json!({"command": "sh -c 'echo boom >&2; exit 3'"}), &ctx())
            .await
            .expect("command should run");
        assert_eq!(out["exit_code"], 3);
        assert!(out["stderr"].as_str().unwrap().contains("boom"));
    }

    #[tokio::test]
    async fn toolbox_call_reruns_and_bypasses_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("counter");
        let cmd = format!(
            "sh -c 'echo x >> {}; wc -l < {}'",
            counter.display(),
            counter.display()
        );
        let toolbox = crate::toolbox::ToolBox::new_with_local_exec(
            dir.path().to_path_buf(),
            vec![cmd.clone()],
            30,
        );
        let first = toolbox
            .call("local_exec", json!({"command": cmd.clone()}))
            .await
            .unwrap();
        let second = toolbox
            .call("local_exec", json!({"command": cmd}))
            .await
            .unwrap();
        assert_eq!(first["stdout"].as_str().unwrap().trim(), "1");
        // A second identical call must re-run, not return the cached first.
        assert_eq!(second["stdout"].as_str().unwrap().trim(), "2");
    }

    #[test]
    fn toolbox_registers_local_exec_only_when_requested() {
        let tmp = std::env::temp_dir();
        let plain = crate::toolbox::ToolBox::new(tmp.clone());
        assert!(plain.local_exec_commands().is_none());
        let plain_names: Vec<String> = plain
            .get_declarations_generic()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(!plain_names.iter().any(|n| n == "local_exec"));

        let with = crate::toolbox::ToolBox::new_with_local_exec(tmp, vec!["make".to_string()], 30);
        assert_eq!(
            with.local_exec_commands().map(|c| c.to_vec()),
            Some(vec!["make".to_string()])
        );
        let with_names: Vec<String> = with
            .get_declarations_generic()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(with_names.iter().any(|n| n == "local_exec"));
    }

    fn ctx_in(path: &std::path::Path) -> SashikoToolContext {
        SashikoToolContext {
            worktree_path: path.to_path_buf(),
            active_patch_files: RwLock::new(Vec::new()),
            virtual_head: RwLock::new(None),
            cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    #[tokio::test]
    async fn scrubs_the_environment() {
        // The child must not see arbitrary variables from the test process.
        unsafe { std::env::set_var("SASHIKO_SECRET_TEST", "leaked") };
        let tool = LocalExecTool::new(
            vec!["sh -c 'echo ${SASHIKO_SECRET_TEST:-unset}'".to_string()],
            30,
        );
        let out = tool
            .call(
                json!({"command": "sh -c 'echo ${SASHIKO_SECRET_TEST:-unset}'"}),
                &ctx(),
            )
            .await
            .expect("command should run");
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "unset");
        unsafe { std::env::remove_var("SASHIKO_SECRET_TEST") };
    }

    #[tokio::test]
    async fn runs_in_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let tool = LocalExecTool::new(vec!["pwd".to_string()], 30);
        let out = tool
            .call(json!({"command": "pwd"}), &ctx_in(dir.path()))
            .await
            .expect("command should run");
        let printed = std::fs::canonicalize(out["stdout"].as_str().unwrap().trim()).unwrap();
        assert_eq!(printed, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[tokio::test]
    async fn timeout_returns_a_structured_result() {
        let tool = LocalExecTool::new(vec!["sleep 5".to_string()], 1);
        let out = tool
            .call(json!({"command": "sleep 5"}), &ctx())
            .await
            .expect("a timeout is a result, not an error");
        assert_eq!(out["timed_out"], true);
        assert!(out["exit_code"].is_null());
    }

    #[test]
    fn truncate_tail_keeps_the_end_and_respects_utf8() {
        // Long ASCII tail.
        let long = "a".repeat(10_000);
        let out = truncate_tail(&long, 100);
        assert!(out.starts_with("[earlier output truncated]"));
        assert!(out.len() <= 100 * 3 + 64);
        // A multi-byte character straddling the cut must not panic.
        let mb = "é".repeat(5_000);
        let _ = truncate_tail(&mb, 100);
        // A single very long line with a trailing newline keeps some output.
        let one_line = format!("{}\n", "b".repeat(10_000));
        let out = truncate_tail(&one_line, 100);
        assert!(out.contains('b'), "a single long line must not collapse");
    }

    #[test]
    fn build_budget_exhausts_after_the_cap() {
        reset_local_exec_budget();
        for _ in 0..MAX_LOCAL_EXEC_CALLS {
            assert!(consume_local_exec_budget());
        }
        assert!(!consume_local_exec_budget());
        reset_local_exec_budget();
    }

    #[tokio::test]
    async fn grouped_timeout_kills_the_process_group() {
        // A shell that starts a background sleeper; the group kill must reach it.
        let tool = LocalExecTool::new(vec!["sh -c 'sleep 5 & sleep 5; wait'".to_string()], 1);
        let out = tool
            .call(
                json!({"command": "sh -c 'sleep 5 & sleep 5; wait'"}),
                &ctx(),
            )
            .await
            .expect("timeout returns a result");
        assert_eq!(out["timed_out"], true);
    }

    #[tokio::test]
    async fn repeated_calls_are_not_cached() {
        // local_exec must re-run every call: a previous build may have changed
        // the tree, so a cached result would be stale.
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("counter");
        let cmd = format!(
            "sh -c 'echo x >> {}; wc -l < {}'",
            counter.display(),
            counter.display()
        );
        let tool = LocalExecTool::new(vec![cmd.clone()], 30);
        let first = tool
            .call(json!({"command": cmd.clone()}), &ctx_in(dir.path()))
            .await
            .unwrap();
        let second = tool
            .call(json!({"command": cmd}), &ctx_in(dir.path()))
            .await
            .unwrap();
        assert_eq!(first["stdout"].as_str().unwrap().trim(), "1");
        assert_eq!(second["stdout"].as_str().unwrap().trim(), "2");
    }

    #[test]
    fn toolbox_skips_local_exec_for_blank_allowlist() {
        let tmp = std::env::temp_dir();
        let with = crate::toolbox::ToolBox::new_with_local_exec(
            tmp,
            vec!["   ".to_string(), "	".to_string()],
            30,
        );
        assert!(with.local_exec_commands().is_none());
        let names: Vec<String> = with
            .get_declarations_generic()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(!names.iter().any(|n| n == "local_exec"));
    }
}
