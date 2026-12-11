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

/// How many local_exec builds one review may run.
pub(crate) const MAX_LOCAL_EXEC_CALLS: usize = 4;

/// Keep the tail of `content` (build errors appear at the end) within a rough
/// `max_tokens` byte budget, marking when the head was dropped.
fn truncate_tail(content: &str, max_tokens: usize) -> (String, bool) {
    let budget_bytes =
        max_tokens.saturating_mul(crate::ai::token_budget::TokenBudget::BYTES_PER_TOKEN);
    if content.len() <= budget_bytes {
        return (content.to_string(), false);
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
    (format!("[earlier output truncated]\n{}", tail), true)
}

pub struct LocalExecTool {
    commands: Vec<String>,
    timeout: Duration,
    /// Builds remaining for the whole review; shared by every patch and retry.
    budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl LocalExecTool {
    pub fn new(
        commands: Vec<String>,
        timeout_seconds: u64,
        budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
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
            budget,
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

        // Charge the per-review build budget only for accepted commands.
        if self
            .budget
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            >= MAX_LOCAL_EXEC_CALLS
        {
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
        let (stdout_tail, stdout_truncated) = truncate_tail(&stdout, 10_000);
        let (stderr_tail, _) = truncate_tail(&stderr, 4_000);

        Ok(json!({
            "exit_code": output.status.code(),
            "stdout": stdout_tail,
            "stderr": stderr_tail,
            "stdout_capped": output.stdout_capped || stdout_truncated,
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
            active_patch_identifiers: RwLock::new(std::collections::HashSet::new()),
            virtual_head: RwLock::new(None),
            spec_corpus: None,
            cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    #[tokio::test]
    async fn runs_an_allowlisted_command() {
        let tool = LocalExecTool::new(vec!["printf allowed".to_string()], 30, test_budget());
        let out = tool
            .call(json!({"command": "printf allowed"}), &ctx())
            .await
            .expect("allowlisted command should run");
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "allowed");
    }

    #[tokio::test]
    async fn rejects_a_command_not_in_the_allowlist() {
        let tool = LocalExecTool::new(vec!["printf allowed".to_string()], 30, test_budget());
        let err = tool
            .call(json!({"command": "id"}), &ctx())
            .await
            .expect_err("non-allowlisted command must be rejected");
        assert!(err.to_string().contains("allowlist"), "{err:#}");
    }

    #[tokio::test]
    async fn rejects_an_empty_command() {
        let tool = LocalExecTool::new(vec!["printf allowed".to_string()], 30, test_budget());
        let err = tool
            .call(json!({"command": "  "}), &ctx())
            .await
            .expect_err("empty command must be rejected");
        assert!(err.to_string().contains("Empty"), "{err:#}");
    }

    #[tokio::test]
    async fn parameters_exposes_the_allowlist_as_an_enum() {
        let tool = LocalExecTool::new(
            vec!["make -j8".to_string(), "cargo build".to_string()],
            30,
            test_budget(),
        );
        let params = tool.parameters();
        assert_eq!(
            params["properties"]["command"]["enum"],
            json!(["make -j8", "cargo build"])
        );
    }

    #[tokio::test]
    async fn reports_nonzero_exit_and_stderr() {
        let tool = LocalExecTool::new(
            vec!["sh -c 'echo boom >&2; exit 3'".to_string()],
            30,
            test_budget(),
        );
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
            test_budget(),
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
        assert!(!declares_local_exec(&plain));

        let with = crate::toolbox::ToolBox::new_with_local_exec(
            tmp,
            vec!["make".to_string()],
            30,
            test_budget(),
        );
        assert!(declares_local_exec(&with));
    }

    fn declares_local_exec(toolbox: &crate::toolbox::ToolBox) -> bool {
        toolbox
            .get_declarations_generic()
            .into_iter()
            .any(|t| t.name == "local_exec")
    }

    #[test]
    fn constructor_trims_deduplicates_and_clamps_the_timeout() {
        let tool = LocalExecTool::new(
            vec![
                "  make  ".to_string(),
                "make".to_string(),
                "   ".to_string(),
                "cargo build".to_string(),
            ],
            0,
            test_budget(),
        );
        assert_eq!(tool.commands, vec!["make", "cargo build"]);
        assert_eq!(tool.timeout, Duration::from_secs(1));

        let tool = LocalExecTool::new(vec!["make".to_string()], 10_000, test_budget());
        assert_eq!(tool.timeout, Duration::from_secs(600));
    }

    #[tokio::test]
    async fn toolbox_serializes_concurrent_local_exec_calls() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("order");
        let cmd = format!(
            "sh -c 'echo start >> {0}; sleep 0.2; echo end >> {0}'",
            log.display()
        );
        let toolbox = std::sync::Arc::new(crate::toolbox::ToolBox::new_with_local_exec(
            dir.path().to_path_buf(),
            vec![cmd.clone()],
            30,
            test_budget(),
        ));
        let (first, second) = tokio::join!(
            toolbox.call("local_exec", json!({"command": cmd.clone()})),
            toolbox.call("local_exec", json!({"command": cmd})),
        );
        first.unwrap();
        second.unwrap();
        let order = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            order.lines().collect::<Vec<_>>(),
            ["start", "end", "start", "end"],
            "local_exec calls must not overlap: {order}"
        );
    }

    fn test_budget() -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0))
    }

    fn ctx_in(path: &std::path::Path) -> SashikoToolContext {
        SashikoToolContext {
            worktree_path: path.to_path_buf(),
            active_patch_files: RwLock::new(Vec::new()),
            active_patch_identifiers: RwLock::new(std::collections::HashSet::new()),
            virtual_head: RwLock::new(None),
            spec_corpus: None,
            cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    #[tokio::test]
    async fn scrubs_the_environment() {
        // Pick a variable that exists in this process but is not on
        // local_exec's allowlist (nor one the shell sets itself), and require
        // it to be absent from the build. This checks the real scrub without
        // mutating the parallel test process or assuming a closed set of
        // shell-added variables.
        let allowed = ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM"];
        let shell_added = [
            "PWD",
            "OLDPWD",
            "SHLVL",
            "_",
            "BASH",
            "BASHOPTS",
            "BASH_VERSION",
            "BASH_EXECUTION_STRING",
            "EUID",
            "UID",
            "PPID",
            "SHELLOPTS",
        ];
        let probe = std::env::vars_os()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .find(|name| {
                !name.is_empty()
                    && !allowed.contains(&name.as_str())
                    && !shell_added.contains(&name.as_str())
            })
            .expect("the test process should carry at least one non-allowlisted variable");
        let tool = LocalExecTool::new(vec!["env".to_string()], 30, test_budget());
        let out = tool
            .call(json!({"command": "env"}), &ctx())
            .await
            .expect("command should run");
        assert!(
            !out["stdout"]
                .as_str()
                .unwrap()
                .lines()
                .any(|line| line.split('=').next() == Some(probe.as_str())),
            "local_exec leaked {probe} into the build"
        );
    }

    #[tokio::test]
    async fn runs_in_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let tool = LocalExecTool::new(vec!["pwd".to_string()], 30, test_budget());
        let out = tool
            .call(json!({"command": "pwd"}), &ctx_in(dir.path()))
            .await
            .expect("command should run");
        let printed = std::fs::canonicalize(out["stdout"].as_str().unwrap().trim()).unwrap();
        assert_eq!(printed, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[tokio::test]
    async fn timeout_returns_a_structured_result() {
        let tool = LocalExecTool::new(vec!["sleep 5".to_string()], 1, test_budget());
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
        let (out, truncated) = truncate_tail(&long, 100);
        assert!(truncated);
        assert!(out.starts_with("[earlier output truncated]"));
        assert!(out.len() <= 100 * 3 + 64);
        // A multi-byte character straddling the cut must not panic.
        let mb = "é".repeat(5_000);
        let _ = truncate_tail(&mb, 100);
        // A single very long line with a trailing newline keeps some output.
        let one_line = format!("{}\n", "b".repeat(10_000));
        let (out, _) = truncate_tail(&one_line, 100);
        assert!(out.contains('b'), "a single long line must not collapse");
    }

    #[tokio::test]
    async fn budget_exhaustion_rejects_the_next_build() {
        let budget = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(MAX_LOCAL_EXEC_CALLS));
        let tool = LocalExecTool::new(vec!["true".to_string()], 30, budget);
        let err = tool
            .call(json!({"command": "true"}), &ctx())
            .await
            .expect_err("the budget is exhausted");
        assert!(err.to_string().contains("budget"), "{err:#}");
    }

    #[tokio::test]
    async fn grouped_timeout_kills_the_process_group() {
        // The shell starts a background grandchild that would write a marker
        // after three seconds; killing only the shell would let it survive.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let command = format!(
            "sh -c 'echo before-timeout; (sleep 3; echo survived > {} ) & sleep 5; wait'",
            marker.display()
        );
        let tool = LocalExecTool::new(vec![command.clone()], 1, test_budget());
        let out = tool
            .call(json!({"command": command}), &ctx_in(dir.path()))
            .await
            .expect("timeout returns a result");
        assert_eq!(out["timed_out"], true);
        assert!(
            out["stdout"].as_str().unwrap().contains("before-timeout"),
            "partial output must survive the timeout: {:?}",
            out["stdout"]
        );
        // Give a surviving grandchild time to run past its sleep.
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
        assert!(
            !marker.exists(),
            "the background grandchild outlived the process-group kill"
        );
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
        let tool = LocalExecTool::new(vec![cmd.clone()], 30, test_budget());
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
            test_budget(),
        );
        assert!(!declares_local_exec(&with));
    }
}
