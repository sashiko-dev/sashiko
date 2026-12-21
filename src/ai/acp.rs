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

//! One isolated ACP v1 session per provider request. The SDK handles
//! bidirectional JSON-RPC and routes updates to the active session.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::util::MatchDispatch;
use agent_client_protocol::v1::schema::{
    Implementation, InitializeRequest, McpServer, McpServerHttp, NewSessionRequest,
    PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionValue, SessionConfigSelect, SessionConfigSelectOptions,
    SessionConfigValueId, SetSessionConfigOptionRequest, StopReason,
};
use agent_client_protocol::v1::{ConnectionTo, Dispatch, SessionMessage};
use agent_client_protocol::{Agent, ByteStreams, Client};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::debug;
use tracing::instrument::WithSubscriber;

use super::AiUsage;
use super::cli_common::{GroupGuard, kill_and_reap, spawn_cli};
use super::token_budget::TokenBudget;
use super::{AiErrorClass, ClassifyAiError, DEFAULT_RETRY_AFTER};
use crate::utils::redact_secret;

const STDERR_PREVIEW_LIMIT: usize = 4096;

/// One ACP subprocess invocation.
pub struct AcpProcess {
    pub label: String,
    pub binary: String,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

pub struct AcpPrompt {
    pub text: String,
    pub usage: AiUsage,
    pub truncated: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AcpError {
    message: String,
    class: AiErrorClass,
}

impl AcpError {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            class: AiErrorClass::Fatal,
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            class: AiErrorClass::Transient {
                retry_after: DEFAULT_RETRY_AFTER,
            },
        }
    }
}

impl ClassifyAiError for AcpError {
    fn ai_error_class(&self) -> AiErrorClass {
        self.class
    }

    fn ai_error_detail(&self) -> Option<&str> {
        matches!(self.class, AiErrorClass::RateLimit { .. }).then_some(&self.message)
    }
}

fn classify_acp_failure(error: &anyhow::Error) -> AiErrorClass {
    let Some(error) = error.downcast_ref::<agent_client_protocol::Error>() else {
        return AiErrorClass::Fatal;
    };
    match error.code.value() {
        -32003 | 429 => AiErrorClass::RateLimit {
            retry_after: DEFAULT_RETRY_AFTER,
        },
        -32004 | -32603 | 500..=599 => AiErrorClass::Transient {
            retry_after: DEFAULT_RETRY_AFTER,
        },
        _ => AiErrorClass::Fatal,
    }
}

impl AcpPrompt {
    pub fn into_response(self) -> super::AiResponse {
        super::AiResponse {
            content: Some(self.text),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            usage: Some(self.usage),
            truncated: self.truncated,
        }
    }

    pub fn parse(self, label: &str) -> Result<super::AiResponse> {
        if self.truncated {
            return Ok(self.into_response());
        }
        super::cli_common::parse_inner_response(label, &self.text, Some(self.usage))
    }
}

type PermissionCheck<'a> =
    dyn Fn(&RequestPermissionRequest) -> Result<(), &'static str> + Sync + 'a;

// Creation can also be cancelled before the agent starts.
pub(super) struct Workspace(Option<tempfile::TempDir>);

impl Workspace {
    pub async fn create() -> Result<(Self, PathBuf)> {
        tokio::task::spawn_blocking(|| {
            let dir = tempfile::tempdir()?;
            let path = dir.path().to_owned();
            Ok((Self(Some(dir)), path))
        })
        .await?
    }

    fn close(&mut self) -> tokio::task::JoinHandle<()> {
        let dir = self.0.take();
        tokio::task::spawn_blocking(move || drop(dir))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // Shutdown may drop the cleanup task outside an entered runtime.
        // In that case let the TempDir field clean itself up inline.
        if self.0.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            drop(self.close());
        }
    }
}

#[derive(Default)]
pub(super) struct Options<'a> {
    pub workspace: Option<Workspace>,
    pub deadline: Option<(tokio::time::Instant, AcpError)>,
    pub conversation: Option<uuid::Uuid>,
    pub selections: Vec<(&'static str, &'a str)>,
    pub server: Option<McpServerHttp>,
    pub allow_once: Option<&'a PermissionCheck<'a>>,
}

fn selector<'a>(options: &'a [SessionConfigOption], key: &str) -> Result<&'a SessionConfigSelect> {
    let option = options
        .iter()
        .find(|opt| opt.id.0.as_ref() == key)
        .with_context(|| format!("agent did not offer the {key} option"))?;
    let SessionConfigKind::Select(select) = &option.kind else {
        anyhow::bail!("ACP option {key} is not a selector");
    };
    Ok(select)
}

// Stable IDs take precedence. A display name is useful when the agent
// assigns opaque IDs, but never choose silently between duplicate labels.
fn resolve_choice(
    select: &SessionConfigSelect,
    key: &str,
    wanted: &str,
) -> Result<SessionConfigValueId> {
    let choices: Vec<_> = match &select.options {
        SessionConfigSelectOptions::Ungrouped(items) => items.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|g| &g.options).collect()
        }
        _ => anyhow::bail!("unsupported ACP selector for {key}"),
    };
    if let Some(item) = choices.iter().find(|item| item.value.0.as_ref() == wanted) {
        return Ok(item.value.clone());
    }
    let mut matches = choices
        .iter()
        .filter(|item| item.name.eq_ignore_ascii_case(wanted));
    let item = matches
        .next()
        .with_context(|| format!("agent does not offer {key}={wanted}"))?;
    ensure!(
        matches.next().is_none(),
        "ambiguous {key}={wanted}; use an option ID"
    );
    Ok(item.value.clone())
}

impl AcpProcess {
    pub fn transient_timeout(label: &str, seconds: u64) -> AcpError {
        AcpError::transient(format!("{label} timed out after {seconds} seconds"))
    }

    pub async fn run_prompt(
        &self,
        prompt: &str,
        workspace: Option<tempfile::TempDir>,
        seconds: u64,
    ) -> Result<AcpPrompt> {
        let deadline = tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_secs(seconds))
            .context("invalid ACP timeout")?;
        self.run_configured(
            prompt,
            Options {
                workspace: workspace.map(|dir| Workspace(Some(dir))),
                deadline: Some((deadline, Self::transient_timeout(&self.label, seconds))),
                ..Default::default()
            },
        )
        .await
    }

    pub(super) async fn run_configured(
        &self,
        prompt: &str,
        mut options: Options<'_>,
    ) -> Result<AcpPrompt> {
        let cwd = std::path::absolute(self.working_dir.as_deref().unwrap_or(".".as_ref()))?;
        let mut cmd = Command::new(&self.binary);
        cmd.args(&self.args)
            .envs(&self.env)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = spawn_cli(&mut cmd)
            .with_context(|| format!("Failed to spawn {}. Is it installed?", self.label))?;
        let mut group = GroupGuard::new(child.id().map(|id| id as i32));
        let stdin = child.stdin.take().context("missing ACP stdin")?;
        let stdout = child.stdout.take().context("missing ACP stdout")?;
        let stderr = child.stderr.take().context("missing ACP stderr")?;
        // Dropping the sender on cancellation must still reap the agent
        // before releasing its workspace.
        let workspace = options.workspace.take();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let cleanup = tokio::spawn(async move {
            let _ = stopped.await;
            kill_and_reap(&mut child, &mut group).await;
            if let Some(mut workspace) = workspace {
                let _ = workspace.close().await;
            }
        });
        let deadline = options.deadline.take();
        let mut preview = String::new();
        let secret = options
            .server
            .as_ref()
            .and_then(|s| s.headers.first())
            .and_then(|h| h.value.strip_prefix("Bearer "))
            .map(str::to_owned);
        let scrub = |s: String| match &secret {
            Some(token) => s.replace(token, "[REDACTED]"),
            None => s,
        };
        let result = {
            let drain = async {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    record_stderr_line(&mut preview, &self.label, &scrub(line));
                }
            };
            let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
            // The SDK's protocol-level traces can include complete prompts.
            let diagnostics = tracing::dispatcher::get_default(Clone::clone);
            let run = Client
                .v1()
                .connect_with(streams, async |cx: ConnectionTo<Agent>| {
                    Ok(exchange(cx, cwd, prompt, options, &diagnostics).await)
                })
                .with_subscriber(tracing::subscriber::NoSubscriber::default());
            tokio::pin!(run);
            tokio::pin!(drain);
            let wait = async {
                tokio::select! {
                    () = &mut drain => (run.await, true),
                    result = &mut run => (result, false),
                }
            };
            let outcome = match deadline {
                Some((at, error)) => tokio::time::timeout_at(at, wait).await.map_err(|_| error),
                None => Ok(wait.await),
            };
            drop(stop);
            cleanup.await?;
            let (result, drained) = outcome?;
            // A descendant can retain stderr after the agent exits.
            if !drained {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), drain).await;
            }
            result
        };
        match result.map_err(anyhow::Error::from).and_then(|inner| inner) {
            Ok(mut reply) => {
                reply.text = scrub(reply.text);
                Ok(reply)
            }
            Err(e) => Err(AcpError {
                message: format!(
                    "{}: {}{}",
                    self.label,
                    redact_secret(&scrub(format!("{e:#}"))),
                    stderr_context(&preview)
                ),
                class: classify_acp_failure(&e),
            }
            .into()),
        }
    }
}

fn permission_outcome(
    req: RequestPermissionRequest,
    active: &agent_client_protocol::v1::schema::SessionId,
    agent_tools: bool,
    allow_once: Option<&PermissionCheck<'_>>,
) -> Result<RequestPermissionOutcome, &'static str> {
    if !agent_tools {
        return Err("no tool bridge");
    }
    if req.session_id != *active {
        return Err("session mismatch");
    }
    allow_once.ok_or("no permission handler")?(&req)?;
    let option = req
        .options
        .into_iter()
        .find(|o| o.kind == PermissionOptionKind::AllowOnce)
        .ok_or("no allow_once option")?;
    Ok(RequestPermissionOutcome::Selected(
        SelectedPermissionOutcome::new(option.option_id),
    ))
}

async fn exchange(
    cx: ConnectionTo<Agent>,
    cwd: PathBuf,
    prompt: &str,
    options: Options<'_>,
    diagnostics: &tracing::Dispatch,
) -> Result<AcpPrompt> {
    // Restore the caller's subscriber only for our metadata, never for SDK traffic.
    let started = std::time::Instant::now();
    let conversation = options.conversation.unwrap_or_else(uuid::Uuid::new_v4);
    let event = |step: &'static str, detail: &'static str| {
        tracing::dispatcher::with_default(diagnostics, || {
            tracing::trace!(target: "sashiko::ai::acp_events", %conversation,
                elapsed_ms = started.elapsed().as_millis(), step, detail, "acp_event");
        });
    };
    event("initialize", "start");
    let init = InitializeRequest::new(ProtocolVersion::V1)
        .client_info(Implementation::new("sashiko", env!("CARGO_PKG_VERSION")));
    let peer = cx
        .send_request(init)
        .block_task()
        .await
        .context("initialize")?;
    ensure!(
        peer.protocol_version == ProtocolVersion::V1,
        "unsupported ACP version"
    );
    let agent_tools = options.server.is_some();
    ensure!(
        options.server.is_none() || peer.agent_capabilities.mcp_capabilities.http,
        "agent does not support HTTP MCP servers"
    );
    event(
        "session/new",
        if agent_tools { "http_mcp" } else { "no_bridge" },
    );
    let servers = options.server.into_iter().map(McpServer::Http).collect();
    let setup = cx
        .build_session_from(NewSessionRequest::new(cwd).mcp_servers(servers))
        .block_task()
        .start_session()
        .await
        .context("session/new")?;
    let mut session = setup.session;
    let mut config = setup.response.config_options.unwrap_or_default();
    let mut selected = Vec::new();
    for (key, wanted) in options.selections {
        event("configure", key);
        let select = selector(&config, key)?;
        let value = resolve_choice(select, key, wanted)?;
        if select.current_value != value {
            // Setting the model can change the available effort levels.
            let change = SetSessionConfigOptionRequest::new(
                session.session_id().clone(),
                key,
                SessionConfigOptionValue::value_id(value.clone()),
            );
            config = cx
                .send_request(change)
                .block_task()
                .await
                .with_context(|| format!("session/set_config_option: {key}"))?
                .config_options;
        }
        selected.push((key, value));
    }
    for (key, expected) in selected {
        ensure!(
            selector(&config, key)?.current_value == expected,
            "agent did not apply {key}"
        );
    }
    event("prompt", "start");
    session.send_prompt(prompt)?;
    let mut text = String::new();
    let response = loop {
        match session.read_update().await? {
            SessionMessage::Message(Dispatch::Notification(n))
                if n.method() == "session/update" =>
            {
                if agent_tools && n.params()["update"]["sessionUpdate"] == "tool_call" {
                    // Narration before a tool call isn't part of the answer.
                    text.clear();
                } else if let Some(chunk) = extract_acp_text_chunk(n.params()) {
                    text.push_str(&chunk);
                }
            }
            SessionMessage::Message(other) => {
                let mut denied = None;
                MatchDispatch::new(other.into_raw())
                    .if_request(async |req: RequestPermissionRequest, responder| {
                        let decision = permission_outcome(
                            req,
                            session.session_id(),
                            agent_tools,
                            options.allow_once,
                        );
                        denied = decision.as_ref().err().copied();
                        event("permission", denied.unwrap_or("allow_once"));
                        let decision = decision.unwrap_or(RequestPermissionOutcome::Cancelled);
                        responder.respond(RequestPermissionResponse::new(decision))
                    })
                    .await
                    .otherwise_ignore()?;
                if agent_tools && let Some(reason) = denied {
                    anyhow::bail!(
                        "agent requested an unsupported interactive permission: {reason}"
                    );
                }
            }
            SessionMessage::PromptResponse(response) => {
                break response.context("session/prompt")?;
            }
            _ => continue,
        }
    };
    event("prompt", "response");
    let truncated = match response.stop_reason {
        StopReason::EndTurn => false,
        StopReason::MaxTokens => true,
        other => anyhow::bail!("session/prompt stopped: {other:?}"),
    };
    let usage = match response.usage {
        Some(usage) => AiUsage {
            prompt_tokens: usage.input_tokens.try_into()?,
            completion_tokens: usage.output_tokens.try_into()?,
            total_tokens: usage.total_tokens.try_into()?,
            cached_tokens: usage
                .cached_read_tokens
                .filter(|tokens| *tokens > 0 && *tokens <= usage.input_tokens)
                .map(usize::try_from)
                .transpose()?,
        },
        None => {
            let prompt_tokens = TokenBudget::approximate_tokens(prompt);
            let completion_tokens = TokenBudget::approximate_tokens(&text);
            AiUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
                cached_tokens: None,
            }
        }
    };
    Ok(AcpPrompt {
        text,
        usage,
        truncated,
    })
}

fn record_stderr_line(preview: &mut String, label: &str, line: &str) {
    let redacted = redact_secret(line);
    debug!("[{} stderr] {}", label, redacted);

    if redacted.trim().is_empty() {
        return;
    }

    if !preview.is_empty() {
        preview.push('\n');
    }
    preview.push_str(redacted.trim_end());
    trim_stderr_preview(preview);
}

fn trim_stderr_preview(preview: &mut String) {
    if preview.len() <= STDERR_PREVIEW_LIMIT {
        return;
    }

    let excess = preview.len() - STDERR_PREVIEW_LIMIT;
    let drain_to = preview
        .char_indices()
        .find_map(|(idx, _)| (idx >= excess).then_some(idx))
        .unwrap_or(preview.len());
    preview.drain(..drain_to);
}

fn stderr_context(preview: &str) -> String {
    let preview = preview.trim();
    if preview.is_empty() {
        String::new()
    } else {
        format!("; stderr: {}", preview)
    }
}

// Older agents also send PascalCase tags and arrays of text blocks.
fn extract_acp_text_chunk(params: &Value) -> Option<String> {
    let update = params.get("update")?;
    let update_type = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))?
        .as_str()?;
    if !matches!(update_type, "AgentMessageChunk" | "agent_message_chunk") {
        return None;
    }

    extract_text_content(update.get("content")?)
}

fn extract_text_content(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        Value::Array(items) => {
            let text = items
                .iter()
                .filter_map(extract_text_content)
                .collect::<Vec<_>>()
                .join("");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

#[cfg(all(test, unix))]
pub(super) fn fake_agent(path: &std::path::Path, replies: &[Value]) {
    use serde_json::json;
    // Only the JSON-RPC request ID is dynamic. Use the same executable
    // fixture mechanism as the Goose and Kiro process tests.
    let mut script = String::from("#!/bin/sh\nset -eu\n");
    for reply in replies {
        if let Some(text) = reply.get("stderr") {
            script.push_str(&format!("echo '{}' >&2\n", text.as_str().unwrap()));
        } else if reply.get("method").is_some() {
            script.push_str(&format!("echo '{reply}'\n"));
        } else {
            script.push_str(
                r#"IFS= read -r line
printf '%s\n' "$line" >> "$0.requests"
id=${line#*'"id":'}
id=${id%%,*}
"#,
            );
            let mut frame = reply.clone();
            frame["jsonrpc"] = json!("2.0");
            frame["id"] = json!("ID");
            script.push_str(&format!(
                "echo '{}'\n",
                frame.to_string().replace("\"ID\"", "'\"$id\"'")
            ));
        }
    }
    crate::test_support::write_executable_script(path, &script);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failures_retain_retry_class_through_context() {
        let transient = AiErrorClass::Transient {
            retry_after: DEFAULT_RETRY_AFTER,
        };
        let limited = AiErrorClass::RateLimit {
            retry_after: DEFAULT_RETRY_AFTER,
        };
        for (code, class) in [
            (-32003, limited),
            (429, limited),
            (-32004, transient),
            (-32603, transient),
            (500, transient),
            (599, transient),
            (600, AiErrorClass::Fatal),
            (-32602, AiErrorClass::Fatal),
        ] {
            let rpc: agent_client_protocol::Error =
                serde_json::from_value(json!({"code":code,"message":"agent error"})).unwrap();
            let err = anyhow::Error::new(rpc).context("session/prompt");
            assert_eq!(classify_acp_failure(&err), class);
            let wrapped = anyhow::Error::new(AcpError {
                message: err.to_string(),
                class,
            })
            .context("provider");
            assert_eq!(super::super::classify_ai_error(&wrapped), class);
        }
        for label in ["kiro-cli ACP", "goose acp"] {
            let timeout = AcpProcess::transient_timeout(label, 5);
            assert_eq!(
                timeout.to_string(),
                format!("{label} timed out after 5 seconds")
            );
            let err = anyhow::Error::new(timeout).context("provider");
            assert_eq!(super::super::classify_ai_error(&err), transient);
        }
    }

    #[test]
    fn grouped_choices_prefer_exact_ids_and_reject_ambiguous_labels() {
        let select = serde_json::from_value(json!({
            "currentValue": "1",
            "options": [
                {"group": "a", "name":"A", "options":[{"value":"1","name":"Shared"}]},
                {"group": "b", "name":"B", "options":[
                    {"value":"2","name":"Shared"}, {"value":"3","name":"1"}
                ]}
            ]
        }))
        .unwrap();
        assert_eq!(
            resolve_choice(&select, "model", "1").unwrap().0.as_ref(),
            "1"
        );
        assert!(resolve_choice(&select, "model", "shared").is_err());
        assert!(resolve_choice(&select, "model", "absent").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_prompt_reaps_child_and_removes_workspace_before_timeout_returns() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_owned();
        let process = AcpProcess {
            label: "test".into(),
            binary: "sh".into(),
            args: vec!["-c".into(), "while read -r line; do :; done".into()],
            working_dir: Some(cwd.clone()),
            env: Default::default(),
        };
        let error = process
            .run_prompt("prompt", Some(dir), 0)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            super::super::classify_ai_error(&error),
            AiErrorClass::Transient { .. }
        ));
        assert!(!cwd.exists());
    }

    #[test]
    fn workspace_drop_without_runtime_removes_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        drop(Workspace(Some(dir)));
        assert!(!path.exists());
    }

    #[test]
    fn permissions_require_the_active_session_and_allow_once() {
        let active = agent_client_protocol::v1::schema::SessionId::new("active");
        for id in ["active", "other"] {
            let req =
                serde_json::from_value(json!({"sessionId":id,"toolCall":{"toolCallId":"one"},
                "options":[{"optionId":"always","name":"Always","kind":"allow_always"},
                           {"optionId":"once","name":"Once","kind":"allow_once"}]}))
                .unwrap();
            let decision = permission_outcome(req, &active, true, Some(&|_| Ok(())));
            if id != "active" {
                assert_eq!(decision.as_ref().unwrap_err(), &"session mismatch");
            }
            let decision = decision.unwrap_or(RequestPermissionOutcome::Cancelled);
            let value = serde_json::to_value(decision).unwrap();
            if id == "active" {
                assert_eq!(value["optionId"], "once");
            } else {
                assert_eq!(value["outcome"], "cancelled");
            }
        }
    }

    #[test]
    fn extracts_snake_case_chunk() {
        let input = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "hello"}
                }
            }
        });
        assert_eq!(
            extract_acp_text_chunk(&input["params"]).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn extracts_camel_case_chunk_array() {
        let input = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "AgentMessageChunk",
                    "content": [
                        {"type": "text", "text": "hel"},
                        {"type": "text", "text": "lo"}
                    ]
                }
            }
        });
        assert_eq!(
            extract_acp_text_chunk(&input["params"]).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn ignores_tool_call_updates() {
        let input = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "tool_call", "content": {"text": "ignored"}}
            }
        });
        assert!(extract_acp_text_chunk(&input["params"]).is_none());
    }

    #[test]
    fn trims_preview_to_limit() {
        let mut preview = "x".repeat(STDERR_PREVIEW_LIMIT + 128);
        trim_stderr_preview(&mut preview);
        assert_eq!(preview.len(), STDERR_PREVIEW_LIMIT);
    }

    #[test]
    fn records_and_redacts_stderr() {
        let mut preview = String::new();
        record_stderr_line(&mut preview, "test", "boom token=abc123");
        let context = stderr_context(&preview);
        assert!(context.contains("token=[REDACTED]"));
        assert!(!context.contains("abc123"));
    }

    async fn scripted_turn(stop: &str, cached_read_tokens: u64) -> Result<AcpPrompt> {
        use tokio::io::{AsyncWriteExt, duplex};

        let (client, agent) = duplex(8192);
        let (read, write) = tokio::io::split(client);
        let streams = ByteStreams::new(write.compat_write(), read.compat());
        let driver = Client
            .v1()
            .connect_with(streams, async |cx: ConnectionTo<Agent>| {
                Ok(exchange(
                    cx,
                    PathBuf::from("/tmp"),
                    "task",
                    Options::default(),
                    &tracing::Dispatch::none(),
                )
                .await)
            });
        let peer = async {
            let (read, mut write) = tokio::io::split(agent);
            let mut requests = BufReader::new(read).lines();
            let mut next = async || {
                serde_json::from_str::<Value>(&requests.next_line().await.unwrap().unwrap())
                    .unwrap()
            };
            let mut send = async |msg: Value| {
                write
                    .write_all(format!("{msg}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let init = next().await;
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["clientInfo"]["name"], "sashiko");
            send(json!({"jsonrpc":"2.0", "id":init["id"], "result":{"protocolVersion":1}})).await;
            let new = next().await;
            assert_eq!(new["method"], "session/new");
            assert_eq!(new["params"]["cwd"], "/tmp");
            assert_eq!(new["params"]["mcpServers"], json!([]));
            send(json!({"jsonrpc":"2.0", "id":new["id"], "result":{"sessionId":"active"}})).await;
            let turn = next().await;
            assert_eq!(turn["method"], "session/prompt");
            assert_eq!(turn["params"]["sessionId"], "active");
            assert_eq!(turn["params"]["prompt"][0]["text"], "task");
            // Agent request IDs are independent of the client's pending requests.
            send(
                json!({"jsonrpc":"2.0", "id":turn["id"], "method":"session/request_permission",
                "params":{"sessionId":"active", "toolCall":{"toolCallId":"one"}, "options":[]}}),
            )
            .await;
            let decision = next().await;
            assert_eq!(decision["id"], turn["id"]);
            assert_eq!(decision["result"]["outcome"]["outcome"], "cancelled");
            for (session, kind, text) in [
                ("active", "agent_message_chunk", "abc"),
                ("other", "agent_message_chunk", "ignore"),
                ("active", "agent_thought_chunk", "ignore"),
                ("active", "agent_message_chunk", "def"),
            ] {
                send(json!({"jsonrpc":"2.0", "method":"session/update",
                    "params":{"sessionId":session,"update":{"sessionUpdate":kind,
                    "content":{"type":"text","text":text}}}}))
                .await;
            }
            send(json!({"jsonrpc":"2.0", "id":turn["id"], "result":{
                "stopReason":stop, "usage":{"totalTokens":25,"inputTokens":22,
                    "outputTokens":3,"cachedReadTokens":cached_read_tokens}}}))
            .await;
            write
        };
        let (result, _write) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(driver, peer)
        })
        .await?;
        result?
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn configured_agent_refreshes_choices_and_scrubs_endpoint() -> Result<()> {
        use agent_client_protocol::v1::schema::HttpHeader;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("agent");
        let process = AcpProcess {
            label: "test".into(),
            binary: path.display().to_string(),
            args: vec![],
            working_dir: None,
            env: Default::default(),
        };
        let run = || {
            process.run_configured(
                "task",
                Options {
                    server: Some(McpServerHttp::new("stage", "http://127.0.0.1/mcp").headers(
                        vec![HttpHeader::new(
                            "Authorization",
                            "Bearer private-test-token",
                        )],
                    )),
                    selections: vec![("model", "new"), ("thought_level", "high")],
                    ..Default::default()
                },
            )
        };
        let choice = |id: &str, value: &str, wanted: &str| {
            json!({"id":id,"name":id,"type":"select",
            "currentValue":value,"options":[{"value":wanted,"name":wanted}]})
        };
        let model = choice("model", "new", "new");
        let setup = [
            json!({"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true}}}}),
            json!({"result":{"sessionId":"active","configOptions":[choice("model","old","new")]}}),
            json!({"result":{"configOptions":[model,choice("thought_level","low","high")]}}),
        ];
        fake_agent(&path, &[&setup[..], &setup[2..]].concat());
        let err = run().await.err().unwrap();
        assert!(
            err.to_string().contains("did not apply thought_level"),
            "{err:#}"
        );
        let mut replies = setup.to_vec();
        replies.push(
            json!({"result":{"configOptions":[model,choice("thought_level","high","high")]}}),
        );
        replies.push(json!({"stderr":"trace private-test-token"}));
        replies.push(json!({"error":{"code":429,"message":"rpc private-test-token"}}));
        fake_agent(&path, &replies);
        let err = run().await.err().unwrap().to_string();
        assert!(
            !err.contains("private-test-token")
                && err.contains("trace [REDACTED]")
                && err.contains("rpc [REDACTED]"),
            "{err}"
        );
        replies.pop();
        for update in [
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"before"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"tool"}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"after private-test-token"}}),
        ] {
            replies.push(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"active","update":update}}));
        }
        replies.push(json!({"result":{"stopReason":"end_turn"}}));
        fake_agent(&path, &replies);
        let log = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("sashiko::ai::acp_events=trace")
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(log.reopen()?)
            .finish();
        assert_eq!(
            run().with_subscriber(subscriber).await?.text,
            "after [REDACTED]"
        );
        let events = std::fs::read_to_string(log.path())?;
        assert!(events.contains("TRACE acp_event "), "{events}");
        assert!(events.contains("thought_level"));
        assert!(events.contains("response"));
        for private in ["task", "private-test-token", "before", "after", "127.0.0.1"] {
            assert!(!events.contains(private));
        }
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_is_bidirectional_and_session_scoped() {
        let reply = scripted_turn("end_turn", 12).await.unwrap();
        assert_eq!(reply.text, "abcdef");
        assert_eq!(reply.usage.total_tokens, 25);
        assert_eq!(reply.usage.cached_tokens, Some(12));
    }

    #[tokio::test]
    async fn truncation_and_bad_cache_counts_are_handled() {
        let reply = scripted_turn("max_tokens", 0).await.unwrap();
        assert!(reply.truncated);
        assert!(reply.into_response().truncated);
        assert_eq!(
            scripted_turn("end_turn", 23)
                .await
                .unwrap()
                .usage
                .cached_tokens,
            None
        );
    }

    #[tokio::test]
    async fn partial_messages_are_not_successful_answers() {
        for reason in ["cancelled", "refusal", "max_turn_requests"] {
            let err = scripted_turn(reason, 12).await.err().unwrap();
            assert!(
                err.to_string().contains("session/prompt stopped"),
                "{err:#}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_missing_http_capability_and_unapproved_permission() {
        use tokio::io::{AsyncWriteExt, duplex};

        for http in [false, true] {
            let (client, agent) = duplex(8192);
            let (read, write) = tokio::io::split(client);
            let streams = ByteStreams::new(write.compat_write(), read.compat());
            let allow = |_request: &RequestPermissionRequest| Err("undeclared tool");
            let server = McpServerHttp::new("stage", "http://127.0.0.1:1234/mcp");
            let driver = Client
                .v1()
                .connect_with(streams, async |cx: ConnectionTo<Agent>| {
                    Ok(exchange(
                        cx,
                        PathBuf::from("/tmp"),
                        "task",
                        Options {
                            server: Some(server),
                            allow_once: Some(&allow),
                            ..Default::default()
                        },
                        &tracing::Dispatch::none(),
                    )
                    .await)
                });
            let peer = async {
                let (read, mut write) = tokio::io::split(agent);
                let mut requests = BufReader::new(read).lines();
                let init: Value =
                    serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
                write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","id":init["id"],
                                "result":{"protocolVersion":1,
                                "agentCapabilities":{"mcpCapabilities":{"http":http}}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                if !http {
                    return;
                }
                let new: Value =
                    serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
                write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","id":new["id"],
                                "result":{"sessionId":"active"}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let turn: Value =
                    serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
                write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","id":"permission",
                                "method":"session/request_permission",
                                "params":{"sessionId":"active",
                                "toolCall":{"toolCallId":"one"},"options":[]}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let decision: Value =
                    serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(decision["result"]["outcome"]["outcome"], "cancelled");
                let _ = write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","id":turn["id"],
                                "result":{"stopReason":"end_turn"}})
                        )
                        .as_bytes(),
                    )
                    .await;
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(driver, peer)
            })
            .await
            .unwrap();
            let error = result.unwrap().err().unwrap();
            assert!(
                error.to_string().contains(if http {
                    "unsupported interactive permission: undeclared tool"
                } else {
                    "does not support HTTP MCP"
                }),
                "{error:#}"
            );
        }
    }
}
