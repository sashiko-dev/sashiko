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

//! AI provider that shells out to the Google Antigravity CLI (`agy`).
//!
//! Each request runs `agy` in headless NDJSON streaming mode inside a fresh
//! temporary workspace containing an isolated zero-tool agent definition and a
//! deny-all `PreToolUse` hook backstop, keeping Sashiko's `ToolBox` as the sole
//! tool execution layer.

use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::debug;
use uuid::Uuid;

use super::claude_cli::log_and_redact_stderr;
use super::cli_common::{
    CliIoError, build_prompt, parse_inner_response, spawn_cli, write_prompt_and_wait,
};
use crate::ai::{
    AiErrorClass, AiProvider, AiRequest, AiResponse, AiUsage, ClassifyAiError, DEFAULT_RETRY_AFTER,
    ProviderCapabilities, ReasoningEffort, cache_identity_with,
};
use crate::utils::{redact_secret, utf8_prefix};

/// Idle silence deadline for a single stateless `agy` completion turn. Unlike
/// `codex exec` (which runs a multi-turn agent loop internally), each `agy-cli`
/// invocation executes exactly one completion turn, so 240s leaves ample room
/// for high-effort reasoning without stalling 15m on a wedged SSE stream.
const AGY_IDLE_TIMEOUT: Duration = Duration::from_secs(240);

const ISOLATED_AGENT_NAME: &str = "sashiko-provider";

const ISOLATED_AGENT_HEADER: &str = "---\n\
name: sashiko-provider\n\
description: Stateless Sashiko completion backend with native tools disabled.\n\
tools: []\n\
---\n\
Follow the instructions and JSON response format below strictly.\n\
Native API function calling / tool_use is DISABLED (zero tools are registered in the API; \
never emit native functionCall parts even when <available_tools> are listed below — always \
reply with a plain-text message containing the required raw JSON object).\n\n";

const STREAM_TRIGGER_PROMPT: &str = "Execute the instructions in your system prompt. \
Native API function calling is DISABLED; reply with a plain-text message containing the single required output only.";

const TOOLS_TURN_TRIGGER_PROMPT: &str = "Execute the next step of the instructions in your system prompt.\n\
CRITICAL PROTOCOL RULE: Native API function calling / tool_use is DISABLED (zero tools are registered in the API; \
emitting a native functionCall for git_read_files, git_grep, git_show, git_diff, git_log, git_blame, or git_ls \
will fail with \"unknown tool\").\n\
You MUST respond ONLY with a plain-text assistant message containing a SINGLE raw JSON object:\n\
- To call tools: {\"tool_calls\": [{\"id\": \"c1\", \"function_name\": \"TOOL_NAME\", \"arguments\": {...}}]}\n\
- For your final answer: {\"content\": \"...\"}";

const FINAL_TURN_TRIGGER_PROMPT: &str = "TURN BUDGET EXHAUSTED — NO TOOLS ARE AVAILABLE ON THIS TURN.\n\
Native API function calling is DISABLED. Do NOT emit {\"tool_calls\": ...} and do NOT wrap your answer in {\"content\": ...}.\n\
Using only the evidence already gathered in your system prompt, reply with a plain-text message containing the single required final output matching the requested format/schema.";

const DENY_ALL_HOOKS_JSON: &str = r#"{
  "sashiko-deny-tools": {
    "PreToolUse": [
      {
        "matcher": "*",
        "hooks": [
          {
            "type": "command",
            "command": "printf '{\"decision\":\"deny\",\"reason\":\"Native tools are disabled in Sashiko completion mode.\"}'"
          }
        ]
      }
    ]
  }
}
"#;

const EFFORT_SUFFIXES: [&str; 5] = ["-low", "-medium", "-high", "-xhigh", "-max"];

#[derive(Debug, thiserror::Error)]
pub enum AgyCliError {
    #[error("Failed to spawn agy CLI: {0}")]
    Spawn(String),
    #[error("Failed to create agy CLI working directory: {0}")]
    WorkingDirectory(#[source] std::io::Error),
    #[error("agy CLI produced no output for {0}s")]
    Timeout(u64),
    #[error("agy CLI wait error: {0}")]
    Wait(String),
    #[error("agy CLI stdin write failed: {0}")]
    Stdin(String),
    #[error("agy CLI rate limited: {0}")]
    RateLimit(String),
    #[error("agy CLI transient failure: {0}")]
    Transient(String),
    #[error("agy CLI error: {0}")]
    Cli(String),
    #[error("Failed to parse agy CLI NDJSON output: {0}")]
    Parse(String),
    #[error("agy CLI returned an empty reply")]
    EmptyReply,
}

impl ClassifyAiError for AgyCliError {
    fn ai_error_class(&self) -> AiErrorClass {
        match self {
            Self::Spawn(_) | Self::Cli(_) | Self::Parse(_) => AiErrorClass::Fatal,
            Self::WorkingDirectory(err) if is_permanent_io_error(err) => AiErrorClass::Fatal,
            Self::WorkingDirectory(_)
            | Self::Timeout(_)
            | Self::Wait(_)
            | Self::Stdin(_)
            | Self::Transient(_)
            | Self::EmptyReply => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            Self::RateLimit(_) => AiErrorClass::RateLimit {
                retry_after: DEFAULT_RETRY_AFTER,
            },
        }
    }

    fn ai_error_detail(&self) -> Option<&str> {
        match self {
            Self::RateLimit(msg) | Self::Transient(msg) | Self::Cli(msg) => Some(msg),
            _ => None,
        }
    }
}

fn is_permanent_io_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::NotFound
            | std::io::ErrorKind::InvalidInput
            | std::io::ErrorKind::InvalidFilename
            | std::io::ErrorKind::NotADirectory
            | std::io::ErrorKind::ReadOnlyFilesystem
            | std::io::ErrorKind::Unsupported
    )
}

/// Returns true when `model` ends in an explicit `agy` effort suffix such as
/// `-high` or `-medium`, which conflicts with passing a separate `--effort` flag.
pub fn model_has_effort_suffix(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    EFFORT_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

fn resolve_effective_effort<'a>(
    model: &str,
    configured_effort: Option<&'a str>,
    request_effort: Option<ReasoningEffort>,
) -> Option<&'a str> {
    if let Some(effort) = configured_effort.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(effort);
    }
    if model_has_effort_suffix(model) {
        return None;
    }
    request_effort.map(ReasoningEffort::as_agy_effort)
}

pub fn build_agy_args(model: &str, effort: Option<&str>, log_file: &Path) -> Vec<String> {
    let mut args = vec![
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--disable-slash-commands".to_string(),
        "--sandbox".to_string(),
        "--log-file".to_string(),
        log_file.to_string_lossy().into_owned(),
        "--agent".to_string(),
        ISOLATED_AGENT_NAME.to_string(),
        "--model".to_string(),
        model.to_string(),
    ];
    if let Some(eff) = effort {
        args.push("--effort".to_string());
        args.push(eff.to_string());
    }
    args
}

fn create_isolated_workspace(prompt: String) -> Result<TempDir, std::io::Error> {
    let tmp = tempfile::tempdir()?;
    let agents_dir = tmp.path().join(".agents/agents");
    std::fs::create_dir_all(&agents_dir)?;
    // Place the full Sashiko prompt inside the agent markdown body rather than
    // the stream-json user message: agy truncates stream-json user messages
    // above 200 KB (`<truncated N bytes>`), whereas the agent system body
    // carries full multi-hundred-kilobyte prompts intact.
    let mut agent_doc = String::with_capacity(ISOLATED_AGENT_HEADER.len() + prompt.len() + 1);
    agent_doc.push_str(ISOLATED_AGENT_HEADER);
    agent_doc.push_str(&prompt);
    agent_doc.push('\n');
    std::fs::write(
        agents_dir.join(format!("{ISOLATED_AGENT_NAME}.md")),
        agent_doc,
    )?;
    std::fs::write(tmp.path().join(".agents/hooks.json"), DENY_ALL_HOOKS_JSON)?;
    Ok(tmp)
}

fn encode_stream_input(prompt: &str) -> String {
    let mut line = serde_json::json!({
        "event": "user",
        "message": { "content": prompt }
    })
    .to_string();
    line.push('\n');
    line
}

fn has_http_status_code(lower: &str, code: &str) -> bool {
    for (idx, _) in lower.match_indices(code) {
        let prev = lower[..idx].chars().next_back();
        let next = lower[idx + code.len()..].chars().next();
        // Exclude digits and '.'/':'/'-' adjacent to timestamps or UUID fragments.
        let bad_prev = prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
        let bad_next = next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-');
        if !bad_prev && !bad_next {
            return true;
        }
    }
    false
}

fn summarize_redacted(redacted: &str) -> String {
    if redacted.len() <= 400 {
        return redacted.to_string();
    }
    let head = utf8_prefix(redacted, 180);
    let tail_start = redacted.floor_char_boundary(redacted.len().saturating_sub(200));
    format!("{head} ... {}", &redacted[tail_start..])
}

fn classify_cli_message(raw_msg: &str) -> AgyCliError {
    let redacted = redact_secret(raw_msg.trim());
    let lower = redacted.to_ascii_lowercase();
    let summary = summarize_redacted(&redacted);
    if has_http_status_code(&lower, "429")
        || lower.contains("rate limit")
        || lower.contains("resource_exhausted")
        || lower.contains("quota")
    {
        return AgyCliError::RateLimit(summary);
    }
    if ["500", "502", "503", "504", "529"]
        .iter()
        .any(|c| has_http_status_code(&lower, c))
        || lower.contains("overloaded")
        || lower.contains("gateway timeout")
        || lower.contains("bad gateway")
        || lower.contains("temporarily unavailable")
    {
        return AgyCliError::Transient(summary);
    }
    AgyCliError::Cli(summary)
}

struct ParsedAgyResult {
    text: String,
    usage: Option<AiUsage>,
}

fn extract_conversation_id(raw_stdout: &str) -> Option<Uuid> {
    for line in raw_stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let candidate = val["result"]["conversation_id"]
            .as_str()
            .or_else(|| val["conversation_id"].as_str());
        if let Some(id) = candidate.and_then(|s| Uuid::parse_str(s).ok()) {
            return Some(id);
        }
    }
    None
}

fn find_result_event(raw_stdout: &str) -> Option<Value> {
    for line in raw_stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val["event"].as_str() == Some("result")
        {
            return Some(val);
        }
    }
    None
}

fn parse_agy_stdout(raw_stdout: &str, has_tools: bool) -> Result<ParsedAgyResult, AgyCliError> {
    let outer = find_result_event(raw_stdout).ok_or_else(|| {
        let redacted = redact_secret(raw_stdout.trim());
        let preview = utf8_prefix(&redacted, 200);
        AgyCliError::Parse(format!("missing result event in stdout: {preview}"))
    })?;
    let res = &outer["result"];

    let status = res["status"].as_str().unwrap_or("ERROR");
    if status != "SUCCESS" {
        let err_msg = res["error"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown agy error");
        return Err(classify_cli_message(err_msg));
    }

    let text = res["response"].as_str().unwrap_or("").trim().to_string();
    if has_tools && text.is_empty() {
        return Err(AgyCliError::EmptyReply);
    }
    Ok(ParsedAgyResult {
        text,
        usage: parse_usage(&res["usage"]),
    })
}

fn parse_usage(u: &Value) -> Option<AiUsage> {
    if !u.is_object() {
        return None;
    }
    let input = u["input_tokens"].as_u64().unwrap_or(0) as usize;
    let output = u["output_tokens"].as_u64().unwrap_or(0) as usize;
    let cache_read = u["cache_read_tokens"].as_u64().unwrap_or(0) as usize;
    let reported_total = u["total_tokens"].as_u64().unwrap_or(0) as usize;

    // In agy stream-json, output_tokens already includes thinking_tokens and
    // input_tokens includes cache_read_tokens (input + output == total_tokens).
    // Guard against future builds reporting cache_read outside input_tokens,
    // and drop cached_tokens if it exceeds prompt_tokens.
    let prompt_tokens = if reported_total >= input + cache_read + output && cache_read > 0 {
        input + cache_read
    } else {
        input
    };
    let total_tokens = reported_total.max(prompt_tokens + output);
    let cached_tokens = (cache_read > 0 && cache_read <= prompt_tokens).then_some(cache_read);
    Some(AiUsage {
        prompt_tokens,
        completion_tokens: output,
        total_tokens,
        cached_tokens,
        reasoning_tokens: u["thinking_tokens"].as_u64().map(|tokens| tokens as usize),
    })
}

async fn cleanup_conversation(binary: &Path, conv_id: Uuid) {
    let id_str = conv_id.to_string();
    let mut cmd = Command::new(binary);
    cmd.args(["conversations", "clean", "--yes", "--", &id_str])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    if let Ok(mut child) = cmd.spawn()
        && timeout(Duration::from_secs(10), child.wait())
            .await
            .is_err()
    {
        let _ = child.kill().await;
    }

    if let Some(home) = std::env::var_os("HOME") {
        let brain_dir = Path::new(&home)
            .join(".gemini/antigravity-cli/brain")
            .join(&id_str);
        let _ = tokio::fs::remove_dir_all(brain_dir).await;
    }
}

pub struct AgyCliProvider {
    pub model: String,
    pub binary: String,
    pub effort: Option<String>,
    pub context_window_size: usize,
    pub cleanup_conversations: bool,
}

impl AgyCliProvider {
    async fn cleanup_conversation_from_stdout(&self, raw_stdout: &str) {
        if self.cleanup_conversations
            && let Some(conv_id) = extract_conversation_id(raw_stdout)
        {
            cleanup_conversation(Path::new(&self.binary), conv_id).await;
        }
    }

    async fn generate_with_timeout(
        &self,
        request: AiRequest,
        idle_timeout: Duration,
    ) -> Result<AiResponse> {
        let has_tools = request.tools.as_ref().is_some_and(|t| !t.is_empty());
        let had_prior_tool_calls = request
            .messages
            .iter()
            .any(|m| m.tool_calls.as_ref().is_some_and(|c| !c.is_empty()));
        let trailing_user_feedback = if !has_tools && had_prior_tool_calls {
            request
                .messages
                .last()
                .filter(|m| matches!(m.role, crate::ai::AiRole::User))
                .and_then(|m| m.content.as_deref())
                .filter(|s| !s.trim().is_empty() && s.len() <= 8_192)
                .map(str::to_string)
        } else {
            None
        };
        let mut prompt = build_prompt(&request);
        if !has_tools && had_prior_tool_calls {
            prompt.push_str(
                "\nNo tools are available on this final turn. Do NOT output a tool_calls or \
                 content wrapper; output the final requested stage JSON object directly.\n",
            );
        }
        debug!("agy-cli prompt length: {} chars", prompt.len());

        let workspace = tokio::task::spawn_blocking(move || create_isolated_workspace(prompt))
            .await
            .map_err(|e| AgyCliError::Wait(format!("workspace task join failed: {e:#}")))?
            .map_err(AgyCliError::WorkingDirectory)?;
        let log_file = workspace.path().join("agy-cli.log");
        let effective_effort = resolve_effective_effort(
            &self.model,
            self.effort.as_deref(),
            request.reasoning_effort,
        );

        let mut command = Command::new(&self.binary);
        command
            .args(build_agy_args(&self.model, effective_effort, &log_file))
            .current_dir(workspace.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = spawn_cli(&mut command).map_err(|e| AgyCliError::Spawn(format!("{e:#}")))?;
        let trigger = if has_tools {
            TOOLS_TURN_TRIGGER_PROMPT.to_string()
        } else if had_prior_tool_calls {
            match trailing_user_feedback {
                Some(feedback) => format!("{FINAL_TURN_TRIGGER_PROMPT}\n\n{feedback}"),
                None => FINAL_TURN_TRIGGER_PROMPT.to_string(),
            }
        } else {
            STREAM_TRIGGER_PROMPT.to_string()
        };
        let stdin_payload = encode_stream_input(&trigger);
        let output =
            match write_prompt_and_wait("agy-cli", child, stdin_payload, idle_timeout).await {
                Ok(output) => output,
                Err(CliIoError::Idle(idle)) => {
                    let partial_stdout = String::from_utf8_lossy(&idle.stdout);
                    self.cleanup_conversation_from_stdout(&partial_stdout).await;
                    return Err(AgyCliError::Timeout(idle.after.as_secs()).into());
                }
                Err(CliIoError::Write(err)) => {
                    return Err(AgyCliError::Stdin(format!("{err:#}")).into());
                }
                Err(CliIoError::Read(err) | CliIoError::Wait(err)) => {
                    return Err(AgyCliError::Wait(format!("{err:#}")).into());
                }
            };

        let stderr = log_and_redact_stderr("agy-cli", &output.stderr);
        let raw_stdout = String::from_utf8_lossy(&output.stdout);

        // Always reclaim any temporary conversation created at startup (even on
        // rate-limit, transient, or empty-reply errors) before returning.
        self.cleanup_conversation_from_stdout(&raw_stdout).await;

        if !output.status.success() {
            if let Some(outer) = find_result_event(&raw_stdout)
                && let Some(msg) = outer["result"]["error"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
            {
                return Err(classify_cli_message(msg).into());
            }
            return Err(classify_cli_message(&format!(
                "exited with {}: {}",
                output.status, stderr
            ))
            .into());
        }

        let parsed = parse_agy_stdout(&raw_stdout, has_tools)?;
        let mut resp = parse_inner_response("agy-cli", &parsed.text, parsed.usage)?;
        if !has_tools && resp.tool_calls.is_some() {
            // No tools were offered on this turn; surface any stray tool_calls
            // payload in `content` so stage validation reports the exact schema
            // violation instead of an empty-content EOF error.
            resp.tool_calls = None;
            if resp.content.is_none() {
                resp.content = Some(parsed.text);
            }
        }
        Ok(resp)
    }
}

#[async_trait]
impl AiProvider for AgyCliProvider {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        self.generate_with_timeout(request, AGY_IDLE_TIMEOUT).await
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: self.model.clone(),
            context_window_size: self.context_window_size,
        }
    }

    fn cache_identity(&self) -> String {
        let non_default_bin = (self.binary != "agy").then_some(self.binary.as_str());
        cache_identity_with(
            &self.model,
            &[
                ("binary", non_default_bin),
                ("effort", self.effort.as_deref()),
                ("completion_profile", Some("restricted-v2")),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{AiMessage, AiRole, AiTool};

    fn sample_provider(effort: Option<&str>) -> AgyCliProvider {
        AgyCliProvider {
            model: "gemini-4-carbon".to_string(),
            binary: "agy".to_string(),
            effort: effort.map(str::to_string),
            context_window_size: 1_000_000,
            cleanup_conversations: false,
        }
    }

    #[test]
    fn effort_suffix_detection_and_resolution() {
        assert!(model_has_effort_suffix("gemini-4-carbon-high"));
        assert!(model_has_effort_suffix("gemini-4-neon-xhigh"));
        assert!(!model_has_effort_suffix("gemini-4-carbon"));

        assert_eq!(
            resolve_effective_effort("gemini-4-carbon", None, Some(ReasoningEffort::High)),
            Some("high")
        );
        // Suffixed model slugs reject conflicting --effort flags unless explicitly overridden.
        assert_eq!(
            resolve_effective_effort("gemini-4-carbon-medium", None, Some(ReasoningEffort::High)),
            None
        );
        assert_eq!(
            resolve_effective_effort(
                "gemini-4-carbon-medium",
                Some("medium"),
                Some(ReasoningEffort::High)
            ),
            Some("medium")
        );
    }

    #[test]
    fn build_args_enforces_sandbox_and_stream_json() {
        let log_path = Path::new("/tmp/agy.log");
        let args = build_agy_args("gemini-4-carbon", Some("high"), log_path);
        assert!(args.contains(&"--sandbox".to_string()));
        assert!(args.contains(&"--disable-slash-commands".to_string()));
        assert!(args.contains(&"stream-json".to_string()));
        assert!(args.contains(&"sashiko-provider".to_string()));
        assert!(args.contains(&"--effort".to_string()));
        assert!(args.contains(&"high".to_string()));
    }

    #[test]
    fn isolated_workspace_writes_zero_tool_agent_and_deny_hook() {
        let ws = create_isolated_workspace("SAMPLE_SASHIKO_PROMPT".to_string()).unwrap();
        let agent_md =
            std::fs::read_to_string(ws.path().join(".agents/agents/sashiko-provider.md")).unwrap();
        assert!(agent_md.contains("tools: []"));
        assert!(agent_md.contains("SAMPLE_SASHIKO_PROMPT"));
        let hooks = std::fs::read_to_string(ws.path().join(".agents/hooks.json")).unwrap();
        assert!(hooks.contains("PreToolUse"));
        assert!(hooks.contains("deny"));
    }

    #[test]
    fn parse_usage_does_not_double_count_thinking_tokens() {
        let u = serde_json::json!({
            "input_tokens": 2272,
            "output_tokens": 32,
            "thinking_tokens": 25,
            "cache_read_tokens": 1000,
            "total_tokens": 2304
        });
        let parsed = parse_usage(&u).unwrap();
        assert_eq!(parsed.prompt_tokens, 2272);
        assert_eq!(parsed.completion_tokens, 32);
        assert_eq!(parsed.total_tokens, 2304);
        assert_eq!(parsed.cached_tokens, Some(1000));
        assert_eq!(parsed.reasoning_tokens, Some(25));
        for (thinking, expected) in [(Value::Null, None), (serde_json::json!(0), Some(0))] {
            let mut next = u.clone();
            next["thinking_tokens"] = thinking;
            let parsed = parse_usage(&next).unwrap();
            assert_eq!(parsed.reasoning_tokens, expected);
            assert_eq!(parsed.total_tokens, 2304);
        }
    }

    #[test]
    fn error_classification_distinguishes_rate_limit_transient_and_fatal() {
        let rl = classify_cli_message(&format!(
            "{} HTTP 429 RESOURCE_EXHAUSTED: quota exceeded",
            "x".repeat(500)
        ));
        assert!(matches!(
            rl.ai_error_class(),
            AiErrorClass::RateLimit { .. }
        ));

        let tr = classify_cli_message(&format!("{} HTTP 504 gateway timeout", "y".repeat(500)));
        assert!(matches!(
            tr.ai_error_class(),
            AiErrorClass::Transient { .. }
        ));

        // Timestamps and UUID fragments containing 429 or 502 must stay Fatal.
        let fatal = classify_cli_message(
            "2026-11-28T22:50:12.429Z conv=5548ef3f-0502-4cc8-a777-c1ae33d5bede invalid model selection",
        );
        assert!(matches!(fatal.ai_error_class(), AiErrorClass::Fatal));
    }

    #[test]
    fn cache_identity_tracks_effort() {
        let base = sample_provider(None);
        let high = sample_provider(Some("high"));
        assert_ne!(base.cache_identity(), high.cache_identity());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agy_binary_roundtrip_tool_calls_and_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let clean_marker = tmp.path().join("cleaned.txt");
        let fake_bin = tmp.path().join("fake-agy");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"conversations\" ] && [ \"$2\" = \"clean\" ]; then\n\
               echo \"$5\" > \"{}\"\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             printf '{{\"event\":\"init\",\"conversation_id\":\"5548ef3f-1709-4cc8-a777-c1ae33d5bede\"}}\\n'\n\
             printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"5548ef3f-1709-4cc8-a777-c1ae33d5bede\",\"status\":\"SUCCESS\",\"response\":\"{{\\\"tool_calls\\\":[{{\\\"id\\\":\\\"c1\\\",\\\"function_name\\\":\\\"git_show\\\",\\\"arguments\\\":{{\\\"object\\\":\\\"HEAD\\\"}}}}]}}\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":40,\"thinking_tokens\":20,\"cache_read_tokens\":200,\"total_tokens\":540}}}}}}'\n",
            clean_marker.display()
        );
        crate::test_support::write_executable_script(&fake_bin, &script);

        let provider = AgyCliProvider {
            model: "gemini-4-carbon".to_string(),
            binary: fake_bin.to_string_lossy().into_owned(),
            effort: None,
            context_window_size: 1_000_000,
            cleanup_conversations: true,
        };
        let req = AiRequest {
            system: Some("You are a reviewer.".to_string()),
            messages: vec![AiMessage {
                role: AiRole::User,
                content: Some("Inspect commit.".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            tools: Some(vec![AiTool {
                name: "git_show".to_string(),
                description: "Show object".to_string(),
                parameters: serde_json::json!({"type": "object"}),
            }]),
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: Some(ReasoningEffort::High),
            conversation_id: None,
        };

        let resp = provider
            .generate_with_timeout(req, Duration::from_secs(10))
            .await
            .unwrap();
        let calls = resp.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function_name, "git_show");
        let usage = resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 500);
        assert_eq!(usage.cached_tokens, Some(200));

        let cleaned = std::fs::read_to_string(&clean_marker).unwrap();
        assert_eq!(cleaned.trim(), "5548ef3f-1709-4cc8-a777-c1ae33d5bede");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agy_binary_cleans_conversation_even_on_error_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let clean_marker = tmp.path().join("cleaned_err.txt");
        let fake_bin = tmp.path().join("fake-agy-err");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"conversations\" ] && [ \"$2\" = \"clean\" ]; then\n\
               echo \"$5\" > \"{}\"\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             printf '{{\"event\":\"init\",\"conversation_id\":\"11111111-2222-3333-4444-555555555555\"}}\\n'\n\
             exit 1\n",
            clean_marker.display()
        );
        crate::test_support::write_executable_script(&fake_bin, &script);

        let provider = AgyCliProvider {
            model: "gemini-4-argon".to_string(),
            binary: fake_bin.to_string_lossy().into_owned(),
            effort: None,
            context_window_size: 1_000_000,
            cleanup_conversations: true,
        };
        let req = AiRequest {
            system: None,
            messages: vec![AiMessage {
                role: AiRole::User,
                content: Some("ping".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            tools: None,
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        };

        assert!(
            provider
                .generate_with_timeout(req, Duration::from_secs(10))
                .await
                .is_err()
        );
        let cleaned = std::fs::read_to_string(&clean_marker).unwrap();
        assert_eq!(cleaned.trim(), "11111111-2222-3333-4444-555555555555");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agy_binary_cleans_conversation_on_idle_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let clean_marker = tmp.path().join("cleaned_idle.txt");
        let fake_bin = tmp.path().join("fake-agy-idle");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"conversations\" ] && [ \"$2\" = \"clean\" ]; then\n\
               echo \"$5\" > \"{}\"\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             printf '{{\"event\":\"init\",\"conversation_id\":\"22222222-3333-4444-5555-666666666666\"}}\\n'\n\
             sleep 30\n",
            clean_marker.display()
        );
        crate::test_support::write_executable_script(&fake_bin, &script);

        let provider = AgyCliProvider {
            model: "gemini-4-argon".to_string(),
            binary: fake_bin.to_string_lossy().into_owned(),
            effort: None,
            context_window_size: 1_000_000,
            cleanup_conversations: true,
        };
        let req = AiRequest {
            system: None,
            messages: vec![AiMessage {
                role: AiRole::User,
                content: Some("ping".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            tools: None,
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        };

        let err = provider
            .generate_with_timeout(req, Duration::from_millis(150))
            .await
            .expect_err("idle script should time out");
        assert!(matches!(
            err.downcast_ref::<AgyCliError>(),
            Some(AgyCliError::Timeout(_))
        ));
        let cleaned = std::fs::read_to_string(&clean_marker).unwrap();
        assert_eq!(cleaned.trim(), "22222222-3333-4444-5555-666666666666");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn final_no_tools_turn_sends_explicit_trigger_and_surfaces_stray_tool_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let stdin_capture = tmp.path().join("stdin_final.txt");
        let fake_bin = tmp.path().join("fake-agy-final");
        let script = format!(
            "#!/bin/sh\n\
             cat > \"{}\"\n\
             printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"response\":\"{{\\\"tool_calls\\\":[{{\\\"id\\\":\\\"c1\\\",\\\"function_name\\\":\\\"git_grep\\\",\\\"arguments\\\":{{}}}}]}}\"}}}}'\n",
            stdin_capture.display()
        );
        crate::test_support::write_executable_script(&fake_bin, &script);

        let provider = AgyCliProvider {
            model: "gemini-4-argon".to_string(),
            binary: fake_bin.to_string_lossy().into_owned(),
            effort: None,
            context_window_size: 1_000_000,
            cleanup_conversations: false,
        };
        let req = AiRequest {
            system: Some("sys".to_string()),
            messages: vec![
                AiMessage {
                    role: AiRole::Assistant,
                    content: None,
                    thought: None,
                    thought_signature: None,
                    tool_calls: Some(vec![crate::ai::ToolCall {
                        id: "c1".to_string(),
                        function_name: "git_grep".to_string(),
                        arguments: serde_json::json!({"pattern": "foo"}),
                        thought_signature: None,
                    }]),
                    tool_call_id: None,
                },
                AiMessage {
                    role: AiRole::User,
                    content: Some("TURN BUDGET EXHAUSTED: synthesize JSON now.".to_string()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
            ],
            tools: None,
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        };

        let resp = provider
            .generate_with_timeout(req, Duration::from_secs(10))
            .await
            .unwrap();
        assert!(resp.tool_calls.is_none());
        assert!(resp.content.as_deref().unwrap().contains("tool_calls"));

        let captured = std::fs::read_to_string(&stdin_capture).unwrap();
        assert!(captured.contains("NO TOOLS ARE AVAILABLE ON THIS TURN"));
        assert!(captured.contains("TURN BUDGET EXHAUSTED: synthesize JSON now."));
    }
}
