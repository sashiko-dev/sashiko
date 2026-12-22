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

//! Isolated ACP v1 sessions, optionally retained across a stage's turns.
//! The SDK handles bidirectional JSON-RPC and routes session updates.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::util::MatchDispatch;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, ContentBlock, Implementation, InitializeRequest, McpServer, McpServerHttp,
    NewSessionRequest, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionValue, SessionConfigSelect, SessionConfigSelectOptions,
    SessionConfigValueId, SetSessionConfigOptionRequest, StopReason, SystemPrompt, Usage,
};
use agent_client_protocol::v1::{ConnectionTo, Dispatch, SessionMessage};
use agent_client_protocol::{Agent, ByteStreams, Client};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::LazyLock;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};
use tracing::debug;
use tracing::instrument::WithSubscriber;

use super::AiUsage;
use super::cli_common::{GroupGuard, kill_and_reap, spawn_cli};
use super::token_budget::TokenBudget;
use super::{AiErrorClass, ClassifyAiError, DEFAULT_RETRY_AFTER};
use crate::utils::redact_secret;

mod continuation;
pub(super) use continuation::{Continuation, Followup};

const STDERR_PREVIEW_LIMIT: usize = 4096;

pub(super) static TASKS: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);
pub(super) static SHUTDOWN: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

pub(super) fn ensure_running() -> Result<()> {
    if SHUTDOWN.is_cancelled() {
        return Err(AcpError::shutdown().into());
    }
    Ok(())
}

/// Drain retained actors and workspace removals before the CLI exits.
/// This is process shutdown, not a per-review or per-conversation operation.
pub async fn shutdown() {
    SHUTDOWN.cancel();
    TASKS.close();
    TASKS.wait().await;
}

/// One ACP subprocess invocation.
pub struct AcpProcess {
    pub label: String,
    pub binary: String,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct AcpPrompt {
    pub text: String,
    pub usage: AiUsage,
    pub truncated: bool,
    pub reported_usage: bool,
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct AcpError {
    message: String,
    class: AiErrorClass,
}

impl AcpError {
    pub(super) fn shutdown() -> Self {
        Self::fatal("ACP provider is shutting down")
    }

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
    pub fn into_native_response(self) -> super::AiResponse {
        let reported = self.reported_usage;
        let mut response = self.into_response();
        if !reported {
            response.usage = None;
        }
        response
    }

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

#[cfg(test)]
type UsageObserver<'a> = dyn Fn(&AiUsage, bool) + Sync + 'a;

struct SessionEnd<'a>(&'a (dyn Fn(&'static str, &'static str) + Sync));

impl Drop for SessionEnd<'_> {
    fn drop(&mut self) {
        (self.0)("session", "closed");
    }
}

// Creation can also be cancelled before the agent starts.
pub(super) struct Workspace {
    directory: Option<tempfile::TempDir>,
    // Keep cancellation during creation tracked until removal is scheduled.
    _lifetime: TaskTrackerToken,
}

impl Workspace {
    fn new(dir: tempfile::TempDir) -> Self {
        Self {
            directory: Some(dir),
            _lifetime: TASKS.token(),
        }
    }

    pub async fn create() -> Result<(Self, PathBuf)> {
        ensure_running()?;
        TASKS
            .spawn_blocking(|| {
                ensure_running()?;
                let dir = tempfile::tempdir()?;
                let path = dir.path().to_owned();
                Ok((Self::new(dir), path))
            })
            .await?
    }

    fn close(&mut self) -> tokio::task::JoinHandle<()> {
        let dir = self.directory.take();
        TASKS.spawn_blocking(move || drop(dir))
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // Shutdown may drop the cleanup task outside an entered runtime.
        // In that case let the TempDir field clean itself up inline.
        if self.directory.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            drop(self.close());
        }
    }
}

#[derive(Default)]
pub(super) struct Options<'a> {
    pub workspace: Option<Workspace>,
    pub instructions: Option<&'a str>,
    pub deadline: Option<(tokio::time::Instant, AcpError)>,
    pub conversation: Option<uuid::Uuid>,
    pub selections: Vec<(&'static str, &'a str)>,
    pub server: Option<McpServerHttp>,
    pub allow_once: Option<&'a PermissionCheck<'a>>,
    pub continuation: Option<Continuation>,
    #[cfg(test)]
    pub usage_observer: Option<&'a UsageObserver<'a>>,
}

fn append_instructions(
    mut request: NewSessionRequest,
    capabilities: &AgentCapabilities,
    instructions: &str,
) -> Result<NewSessionRequest> {
    if capabilities.session_capabilities.system_prompt.is_some() {
        return Ok(
            request.system_prompt(SystemPrompt::new(vec![ContentBlock::from(
                instructions.to_owned(),
            )])),
        );
    }
    ensure!(
        capabilities
            .meta
            .as_ref()
            .and_then(|meta| meta.get("antigravity"))
            .and_then(|agy| agy.get("systemPrompt"))
            .and_then(|prompt| prompt.get("append"))
            .and_then(Value::as_bool)
            == Some(true),
        "ACP agent does not advertise session-level system prompt append support"
    );
    request.meta.get_or_insert_default().insert(
        "antigravity".into(),
        serde_json::json!({"systemPrompt":{"append":instructions}}),
    );
    Ok(request)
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
                workspace: workspace.map(Workspace::new),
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
        // Registration precedes the flag check: shutdown must either see
        // this admission or reject it before any subprocess can start.
        let _admission = TASKS.token();
        ensure_running()?;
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
        let cleanup = TASKS.spawn(async move {
            let _ = stopped.await;
            kill_and_reap(&mut child, &mut group).await;
            if let Some(mut workspace) = workspace {
                let _ = workspace.close().await;
            }
        });
        let deadline = if options.continuation.is_none() {
            options.deadline.take()
        } else {
            None
        };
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
            let outcome = tokio::select! {
                biased;
                _ = SHUTDOWN.cancelled() => Err(AcpError::shutdown()),
                outcome = async {
                    match deadline {
                        Some((at, error)) => tokio::time::timeout_at(at, wait).await.map_err(|_| error),
                        None => Ok(wait.await),
                    }
                } => outcome,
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
    mut options: Options<'_>,
    diagnostics: &tracing::Dispatch,
) -> Result<AcpPrompt> {
    let started = std::time::Instant::now();
    let conversation = options.conversation.unwrap_or_else(uuid::Uuid::new_v4);
    let event = |step: &'static str, detail: &'static str| {
        tracing::dispatcher::with_default(diagnostics, || {
            tracing::trace!(target: "sashiko::ai::acp_events", %conversation,
                elapsed_ms = started.elapsed().as_millis(), step, detail, "acp_event");
        });
    };
    let _end = SessionEnd(&event);
    let agent_tools = options.server.is_some();
    let secret = options
        .server
        .as_ref()
        .and_then(|server| server.headers.first())
        .and_then(|header| header.value.strip_prefix("Bearer "))
        .map(str::to_owned);
    let deadline = options.deadline.take();
    let setup = async {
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
        ensure!(
            options.server.is_none() || peer.agent_capabilities.mcp_capabilities.http,
            "agent does not support HTTP MCP servers"
        );
        event(
            "session/new",
            if agent_tools { "http_mcp" } else { "no_bridge" },
        );
        let servers = options
            .server
            .take()
            .into_iter()
            .map(McpServer::Http)
            .collect();
        let mut request = NewSessionRequest::new(cwd).mcp_servers(servers);
        if let Some(instructions) = options.instructions {
            request = append_instructions(request, &peer.agent_capabilities, instructions)?;
            event(
                "instructions",
                if request.system_prompt.is_some() {
                    "standard_append"
                } else {
                    "antigravity_append"
                },
            );
        }
        let setup = cx
            .build_session_from(request)
            .block_task()
            .start_session()
            .await
            .context("session/new")?;
        let session = setup.session;
        let mut config = setup.response.config_options.unwrap_or_default();
        let mut selected = Vec::new();
        for (key, wanted) in options.selections.drain(..) {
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

        Ok::<_, anyhow::Error>(session)
    };
    let mut session = match deadline.as_ref() {
        Some((at, error)) => tokio::time::timeout_at(*at, setup)
            .await
            .map_err(|_| error.clone())??,
        None => setup.await?,
    };
    tracing::dispatcher::with_default(diagnostics, || {
        tracing::trace!(target: "sashiko::ai::acp_events", %conversation,
            native_session = %session.session_id(), "acp_event native session");
    });
    let mut input = prompt.to_owned();
    let mut deadline = deadline;
    loop {
        let generate = prompt_turn(
            &mut session,
            &input,
            agent_tools,
            options.allow_once,
            &event,
            diagnostics,
            conversation,
        );
        let mut reply = match deadline.take() {
            Some((at, error)) => tokio::time::timeout_at(at, generate)
                .await
                .map_err(|_| error)??,
            None => generate.await?,
        };
        if !reply.reported_usage {
            let instructions = options
                .instructions
                .map(TokenBudget::approximate_tokens)
                .unwrap_or_default();
            reply.usage.prompt_tokens = reply.usage.prompt_tokens.saturating_add(instructions);
            reply.usage.total_tokens = reply.usage.total_tokens.saturating_add(instructions);
        }
        // Persistent replies leave through their turn channel before the
        // process-level response scrubber runs.
        if let Some(secret) = &secret {
            reply.text = reply.text.replace(secret, "[REDACTED]");
        }
        #[cfg(test)]
        if let Some(observe) = options.usage_observer {
            observe(&reply.usage, reply.reported_usage);
        }
        tracing::dispatcher::with_default(diagnostics, || {
            tracing::debug!(target: "sashiko::ai::usage", %conversation,
                native_session = %session.session_id(),
                usage_source = if reply.reported_usage { "acp" } else { "estimated" },
                input = reply.usage.prompt_tokens, output = reply.usage.completion_tokens,
                total = reply.usage.total_tokens, reasoning = ?reply.usage.reasoning_tokens,
                cached = ?reply.usage.cached_tokens, "acp_usage");
        });
        let Some(continuation) = options.continuation.as_mut() else {
            return Ok(reply);
        };
        continuation.reply.complete(Ok(reply))?;
        let Some(next) = continuation.requests.recv().await else {
            return Ok(AcpPrompt {
                text: String::new(),
                usage: AiUsage::default(),
                truncated: false,
                reported_usage: false,
            });
        };
        continuation.reply.replace(next.reply)?;
        input = next.prompt;
        deadline = Some(next.deadline);
        event("continue", "delta");
    }
}

async fn prompt_turn(
    session: &mut agent_client_protocol::v1::ActiveSession<'_, Agent>,
    prompt: &str,
    agent_tools: bool,
    allow_once: Option<&PermissionCheck<'_>>,
    event: &(impl Fn(&'static str, &'static str) + Sync),
    diagnostics: &tracing::Dispatch,
    conversation: uuid::Uuid,
) -> Result<AcpPrompt> {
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
                        let decision =
                            permission_outcome(req, session.session_id(), agent_tools, allow_once);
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
    let reported_usage = response.usage.is_some();
    let usage = match response.usage {
        Some(usage) => {
            let input_tokens = inclusive_input_tokens(&usage);
            tracing::dispatcher::with_default(diagnostics, || {
                tracing::trace!(target: "sashiko::ai::acp_events", %conversation,
                    native_session = %session.session_id(), input = usage.input_tokens,
                    output = usage.output_tokens, total = usage.total_tokens,
                    cached_read = ?usage.cached_read_tokens, cached_write = ?usage.cached_write_tokens,
                    normalized_input = input_tokens, "acp_event reported usage");
            });
            AiUsage {
                prompt_tokens: input_tokens.try_into()?,
                completion_tokens: usage.output_tokens.try_into()?,
                total_tokens: usage.total_tokens.try_into()?,
                reasoning_tokens: usage.thought_tokens.map(usize::try_from).transpose()?,
                cached_tokens: usage
                    .cached_read_tokens
                    .filter(|tokens| *tokens > 0 && *tokens <= input_tokens)
                    .map(usize::try_from)
                    .transpose()?,
            }
        }
        None => {
            let prompt_tokens = TokenBudget::approximate_tokens(prompt);
            let completion_tokens = TokenBudget::approximate_tokens(&text);
            AiUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
                cached_tokens: None,
                reasoning_tokens: None,
            }
        }
    };
    Ok(AcpPrompt {
        text,
        usage,
        truncated,
        reported_usage,
    })
}

/// ACP v1 agents use both inclusive input and disjoint cache buckets.
/// Reconcile the latter against the reported total before folding them in.
fn inclusive_input_tokens(usage: &Usage) -> u64 {
    let separate = usage
        .input_tokens
        .checked_add(usage.cached_read_tokens.unwrap_or(0))
        .and_then(|input| input.checked_add(usage.cached_write_tokens.unwrap_or(0)));
    match separate {
        Some(input) if input.checked_add(usage.output_tokens) == Some(usage.total_tokens) => input,
        _ => usage.input_tokens,
    }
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
    fn system_instructions_require_advertised_append_and_preserve_the_full_payload() {
        let instructions = format!(
            "review instructions\n{}\nCandidate G1: final evidence and response contract",
            "Unicode context Ω🧪\n".repeat(25_000)
        );
        assert!(instructions.len() > 300_000);
        for capabilities in [
            json!({"sessionCapabilities":{"systemPrompt":{}}}),
            json!({"_meta":{"antigravity":{"systemPrompt":{"append":true}}}}),
            json!({"sessionCapabilities":{"systemPrompt":{}},
                "_meta":{"antigravity":{"systemPrompt":{"append":true}}}}),
        ] {
            let capabilities: AgentCapabilities = serde_json::from_value(capabilities).unwrap();
            let standard = capabilities.session_capabilities.system_prompt.is_some();
            let request = append_instructions(
                NewSessionRequest::new(PathBuf::from("/isolated")).mcp_servers(vec![
                    McpServer::Http(McpServerHttp::new("stage", "http://127.0.0.1/mcp")),
                ]),
                &capabilities,
                &instructions,
            )
            .unwrap();
            let request = serde_json::to_value(request).unwrap();
            let delivered = if standard {
                assert_eq!(request["systemPrompt"]["mode"], "append");
                assert!(request["_meta"].is_null());
                &request["systemPrompt"]["content"][0]["text"]
            } else {
                assert!(request["systemPrompt"].is_null());
                &request["_meta"]["antigravity"]["systemPrompt"]["append"]
            };
            assert_eq!(delivered.as_str(), Some(instructions.as_str()));
            assert_eq!(request["cwd"], "/isolated");
            assert_eq!(request["mcpServers"][0]["name"], "stage");
        }
        for unsupported in [
            json!({}),
            json!({"_meta":{"antigravity":{"systemPrompt":{"append":false}}}}),
            json!({"_meta":{"antigravity":{"systemPrompt":{"append":"true"}}}}),
            json!({"_meta":{"antigravity":{"systemPrompt":{"override":true}}}}),
        ] {
            let error = append_instructions(
                NewSessionRequest::new(PathBuf::from("/isolated")),
                &serde_json::from_value(unsupported).unwrap(),
                &instructions,
            )
            .unwrap_err();
            assert!(error.to_string().contains("does not advertise"));
            assert_eq!(classify_acp_failure(&error), AiErrorClass::Fatal);
        }
    }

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
        drop(Workspace::new(dir));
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

    async fn scripted_turn(
        stop: &str,
        cached_read_tokens: u64,
        thought_tokens: Option<u64>,
    ) -> Result<AcpPrompt> {
        scripted_turn_observed(stop, cached_read_tokens, thought_tokens, None).await
    }

    async fn scripted_turn_observed(
        stop: &str,
        cached_read_tokens: u64,
        thought_tokens: Option<u64>,
        usage_observer: Option<&UsageObserver<'_>>,
    ) -> Result<AcpPrompt> {
        scripted_turn_usage(
            stop,
            Usage::new(25, 22, 3)
                .cached_read_tokens(cached_read_tokens)
                .thought_tokens(thought_tokens),
            usage_observer,
        )
        .await
    }

    async fn scripted_turn_usage(
        stop: &str,
        usage: Usage,
        usage_observer: Option<&UsageObserver<'_>>,
    ) -> Result<AcpPrompt> {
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
                    Options {
                        usage_observer,
                        ..Default::default()
                    },
                    &tracing::dispatcher::get_default(Clone::clone),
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
                "stopReason":stop, "usage":usage}}))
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
        replies.push(json!({"result":{"stopReason":"end_turn","usage":{
            "totalTokens":25,"inputTokens":2,"outputTokens":3,
            "cachedReadTokens":12,"cachedWriteTokens":8
        }}}));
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
        assert!(events.contains("normalized_input=22"), "{events}");
        for private in ["task", "private-test-token", "before", "after", "127.0.0.1"] {
            assert!(!events.contains(private));
        }
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_is_bidirectional_and_session_scoped() {
        let reply = scripted_turn("end_turn", 12, Some(2)).await.unwrap();
        assert_eq!(reply.text, "abcdef");
        assert_eq!(reply.usage.total_tokens, 25);
        assert_eq!(reply.usage.cached_tokens, Some(12));
        assert_eq!(reply.usage.reasoning_tokens, Some(2));
        assert_eq!(reply.usage.completion_tokens, 3);
    }

    #[tokio::test]
    async fn reasoning_usage_is_optional_and_observed_without_changing_totals() -> Result<()> {
        for count in [None, Some(0), Some(2)] {
            let observed = std::sync::Mutex::new(Vec::new());
            let observer = |usage: &AiUsage, reported| {
                observed.lock().unwrap().push((usage.clone(), reported));
            };
            let reply = scripted_turn_observed("end_turn", 0, count, Some(&observer)).await?;
            assert_eq!(reply.usage.reasoning_tokens, count.map(|c| c as usize));
            assert_eq!(reply.usage.completion_tokens, 3);
            assert_eq!(reply.usage.total_tokens, 25);
            let observed = observed.lock().unwrap();
            assert_eq!(observed.len(), 1);
            assert_eq!(observed[0].0.reasoning_tokens, count.map(|c| c as usize));
            assert_eq!(observed[0].0.total_tokens, 25);
            assert!(observed[0].1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn truncation_and_bad_cache_counts_are_handled() {
        let reply = scripted_turn("max_tokens", 0, None).await.unwrap();
        assert!(reply.truncated);
        assert!(reply.into_response().truncated);
        assert_eq!(
            scripted_turn("end_turn", 23, None)
                .await
                .unwrap()
                .usage
                .cached_tokens,
            None
        );
    }

    #[test]
    fn usage_normalizes_only_reconciled_separate_cache_buckets() {
        for (input, output, total, read, write, expected) in [
            (22, 3, 25, Some(12), None, 22),
            (43_958, 9_054, 62_262, Some(9_250), None, 53_208),
            (2, 3, 25, Some(12), Some(8), 22),
            (10, 3, 25, Some(12), None, 22),
            (10, 3, 25, None, Some(12), 22),
            (22, 3, 25, None, None, 22),
            (22, 3, 25, Some(0), Some(0), 22),
            (22, 3, 100, None, None, 22),
            (22, 3, 100, Some(12), Some(8), 22),
            (22, 3, 25, Some(23), None, 22),
            (u64::MAX, 1, 0, Some(1), None, u64::MAX),
            (0, 1, 0, Some(u64::MAX), Some(1), 0),
            (0, 1, 0, Some(u64::MAX), None, 0),
            (236_943, 76_292, 3_284_947, Some(2_971_712), None, 3_208_655),
        ] {
            let usage = Usage::new(total, input, output)
                .cached_read_tokens(read)
                .cached_write_tokens(write);
            assert_eq!(inclusive_input_tokens(&usage), expected, "{usage:?}");
        }
    }

    #[tokio::test]
    async fn separate_cache_usage_reaches_the_shared_accounting() -> Result<()> {
        let reply = scripted_turn_usage(
            "end_turn",
            Usage::new(3_284_947, 236_943, 76_292).cached_read_tokens(2_971_712),
            None,
        )
        .await?;
        assert!(reply.reported_usage);
        let usage = reply.into_response().usage.unwrap();
        assert_eq!(usage.prompt_tokens, 3_208_655);
        assert_eq!(usage.cached_tokens, Some(2_971_712));
        assert_eq!(usage.completion_tokens, 76_292);
        assert_eq!(usage.total_tokens, 3_284_947);
        assert_eq!(usage.uncached_tokens(), 313_235);
        Ok(())
    }

    #[tokio::test]
    async fn partial_messages_are_not_successful_answers() {
        for reason in ["cancelled", "refusal", "max_turn_requests"] {
            let err = scripted_turn(reason, 12, None).await.err().unwrap();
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

#[cfg(test)]
mod continuation_tests;
