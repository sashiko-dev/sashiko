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

//! AI provider that shells out to the `claude` CLI instead of calling the API directly.
//! This uses the local Claude Code installation (subscription auth) rather than API credits.
//!
//! ## Safety
//!
//! The prompt carries untrusted patch text; `--print` alone keeps native tools.
//! `build_claude_args` disables tools and user/project MCP, skills, hooks,
//! instructions and automatic memory. A conversation runs in a temporary
//! directory of its own, removed with the transcripts Claude Code keeps for it.
//! CLI authentication and inherited environment remain available for routing.
//! Managed policy remains authoritative, including mandatory hooks and
//! instructions; managed MCP configurations can prevent strict-mode startup.
//! These restrictions disable agent functionality, not operating-system
//! access: the CLI is still trusted to read credentials and contact the model.
//!
//! Sashiko's system prompt goes in a file passed with
//! `--append-system-prompt-file`, after Claude Code's own, rather than at the
//! start of the user message: Claude Code marks a cache breakpoint at the end
//! of the system prompt but none inside the first message, so only there can
//! conversations that share a system prompt read it from the cache.
//!
//! A request with tools also gets `--json-schema`. Claude Code serves it with
//! a single StructuredOutput tool that takes the reply object and nothing
//! else, so it gives the model no access to files, commands or the network.

use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::debug;

use super::cli_common::{
    CliIoError, GroupGuard, IDLE_TIMEOUT, build_turns_with, format_instruction,
    parse_inner_response, render_system, render_turns, spawn_cli, write_prompt_and_wait,
    xml_retry_note,
};
use std::sync::Arc;
use tracing::warn;

mod sessions;
use crate::ai::{
    AiErrorClass, AiProvider, AiRequest, AiResponse, AiUsage, ClassifyAiError,
    ProviderCapabilities, ReasoningEffort, cache_identity_with,
};
use crate::utils::{redact_secret, utf8_prefix};
use sessions::{Lineage, PrefixKey, Session, SessionDir, Sessions, release_dir};
pub use sessions::{remove_orphaned_session_files, remove_session_files};

#[derive(Debug, thiserror::Error)]
pub enum ClaudeCliError {
    #[error("Failed to spawn claude CLI: {0}")]
    Spawn(String),
    #[error("Failed to create claude CLI working directory: {0}")]
    WorkingDirectory(#[source] std::io::Error),
    #[error("claude CLI produced no output for {0}s")]
    Timeout(u64),
    #[error("claude CLI wait error: {0}")]
    Wait(String),
    #[error("claude CLI stdin write failed: {0}")]
    Stdin(String),
    #[error("claude CLI error: {0}")]
    Cli(String),
    #[error("claude CLI could not resume its session: {0}")]
    Resume(String),
    #[error("Failed to parse claude CLI JSON output: {0}")]
    Parse(String),
    #[error("claude CLI returned an empty reply to a request with tools")]
    EmptyReply,
    #[error(
        "Claude Code {found} is too old for the claude-cli provider, which needs {MIN_CLAUDE_CODE} or later. Run claude update"
    )]
    TooOld { found: Version },
}

impl ClassifyAiError for ClaudeCliError {
    fn ai_error_class(&self) -> AiErrorClass {
        match self {
            ClaudeCliError::Spawn(_) => AiErrorClass::Fatal,
            ClaudeCliError::WorkingDirectory(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::InvalidFilename
                        | std::io::ErrorKind::NotADirectory
                        | std::io::ErrorKind::ReadOnlyFilesystem
                        | std::io::ErrorKind::Unsupported
                ) =>
            {
                AiErrorClass::Fatal
            }
            // Resource pressure can clear during backoff, including OS errors
            // that std::io does not map to a more specific ErrorKind.
            ClaudeCliError::WorkingDirectory(_) => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            ClaudeCliError::Timeout(_) => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            ClaudeCliError::Wait(_) => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            ClaudeCliError::Stdin(_) => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            ClaudeCliError::Cli(_) => AiErrorClass::Fatal,
            // A retry after the backoff resumes the same session, and a
            // second failure starts the conversation over instead.
            ClaudeCliError::Resume(_) => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            ClaudeCliError::Parse(_) => AiErrorClass::Fatal,
            ClaudeCliError::EmptyReply => AiErrorClass::Transient {
                retry_after: Duration::from_secs(30),
            },
            ClaudeCliError::TooOld { .. } => AiErrorClass::Fatal,
        }
    }
}

pub(crate) fn log_and_redact_stderr(label: &str, stderr: &[u8]) -> String {
    if stderr.is_empty() {
        return String::new();
    }
    let redacted = redact_secret(&String::from_utf8_lossy(stderr));
    for line in redacted.lines() {
        if !line.trim().is_empty() {
            debug!("[{label} stderr] {line}");
        }
    }
    redacted.trim().to_string()
}

fn format_cli_exit_error(
    status: impl std::fmt::Display,
    raw: &str,
    stderr: &str,
) -> ClaudeCliError {
    // Try to extract the actual error message from the JSON output.
    // The CLI emits a JSON object with is_error=true and the reason
    // in the "result" field even when it exits non-zero.
    if let Ok(outer) = serde_json::from_str::<Value>(raw)
        && let Some(msg) = outer["result"].as_str()
    {
        return ClaudeCliError::Cli(redact_secret(msg));
    }
    ClaudeCliError::Cli(format!("exited with {status}: {stderr}"))
}

/// With `--json-schema`, Claude Code returns the reply object in
/// `structured_output` and the same object serialized in `result`
fn extract_cli_result(outer: &Value, has_schema: bool) -> Result<String, ClaudeCliError> {
    if outer["is_error"].as_bool().unwrap_or(false) {
        return Err(ClaudeCliError::Cli(redact_secret(
            outer["result"].as_str().unwrap_or("unknown error"),
        )));
    }
    if has_schema && outer["structured_output"].is_object() {
        return Ok(outer["structured_output"].to_string());
    }
    let result = outer["result"].as_str().unwrap_or("").trim().to_string();
    if has_schema && result.is_empty() {
        return Err(ClaudeCliError::EmptyReply);
    }
    Ok(result)
}

/// A Claude Code release, as claude --version reports it
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl Version {
    /// Reads the release from the start of claude --version output, such as
    /// "2.1.308 (Claude Code)"
    fn parse(output: &str) -> Option<Self> {
        let mut parts = output.split_whitespace().next()?.splitn(3, '.');
        let mut next = || parts.next()?.parse().ok();
        Some(Self(next()?, next()?, next()?))
    }
}

/// The oldest Claude Code known to take every flag claude-cli passes:
/// --exclude-dynamic-system-prompt-sections was verified with 2.1.323 and
/// --append-system-prompt-file, which --help does not list, with 2.1.325.
/// An older one rejects the first flag it does not know, and that error says
/// nothing about the version
const MIN_CLAUDE_CODE: Version = Version(2, 1, 325);

const VERSION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long requests go through unchecked after claude --version could not
/// tell, before the next one asks again
const VERSION_RETRY: Duration = Duration::from_secs(600);

/// The bytes of claude --version's output read. The version is its first
/// word. A binary that writes more than the pipe then holds fails on the
/// closed pipe, and the probe counts as unanswered
const VERSION_READ_LIMIT: u64 = 256;

/// What claude --version said
enum Probe {
    Current,
    Outdated(Version),
    /// It could not be asked, or answered in a form this does not read. The
    /// call itself then fails with its own error, or works
    Unknown,
}

async fn probe_version(binary: &std::ffi::OsStr, timeout: Duration) -> Probe {
    use tokio::io::AsyncReadExt;
    let mut command = Command::new(binary);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let run = async {
        // A launcher that leaves a helper holding stdout keeps the read open
        // until the timeout, which then takes down the helper too
        let mut child = spawn_cli(&mut command)?;
        let mut group = GroupGuard::new(child.id().map(|id| id as i32));
        let mut head = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(VERSION_READ_LIMIT)
                .read_to_end(&mut head)
                .await?;
        }
        let status = child.wait().await?;
        group.disarm();
        Ok::<_, std::io::Error>((status, head))
    };
    let prefix = crate::ai::get_log_prefix();
    let (status, head) = match tokio::time::timeout(timeout, run).await {
        Ok(Ok(done)) => done,
        Ok(Err(e)) => {
            warn!("{prefix}Failed to run claude --version: {e}");
            return Probe::Unknown;
        }
        Err(_) => {
            warn!("{prefix}claude --version gave no answer in {timeout:?}");
            return Probe::Unknown;
        }
    };
    if !status.success() {
        warn!("{prefix}claude --version exited with {status}");
        return Probe::Unknown;
    }
    let text = String::from_utf8_lossy(&head);
    match Version::parse(&text) {
        Some(found) if found < MIN_CLAUDE_CODE => Probe::Outdated(found),
        Some(_) => Probe::Current,
        None => {
            let shown = redact_secret(text.trim());
            warn!(
                "{prefix}Could not read the Claude Code version from {:?}",
                utf8_prefix(&shown, 200)
            );
            Probe::Unknown
        }
    }
}

/// What is known of the installed Claude Code
#[derive(Default)]
enum VersionCheck {
    #[default]
    NotAsked,
    /// Kept for good. A refusal is not kept, so a claude update takes effect
    /// without a restart
    Passed,
    /// The last probe could not tell, and the next one is due at this time
    Unknown(std::time::Instant),
}

#[derive(Default)]
pub struct ClaudeCliProvider {
    pub model: String,
    pub effort: Option<String>,
    sessions: Sessions,
    /// Held while a probe runs, so requests that start together ask once
    version: tokio::sync::Mutex<VersionCheck>,
}

impl ClaudeCliProvider {
    pub fn new(model: String, effort: Option<String>) -> Self {
        Self {
            model,
            effort,
            sessions: Sessions::default(),
            version: Default::default(),
        }
    }
}

/// One claude invocation: a whole conversation in a new session, or the
/// messages a session has not seen yet
struct Turn {
    prompt: String,
    dir: Arc<SessionDir>,
    resume: Option<(String, PrefixKey)>,
}

/// What Claude Code answers when --resume finds no session. It answers a
/// passing overload the same way, so the first one goes to the backoff and
/// a second starts the conversation over. Any other error is the same as on
/// a new conversation and keeps its class
const LOST_SESSION: &str = "No conversation found";

/// Constrains a reply to the tool-calling format `build_prompt` asks for. With
/// `--tools ""` the API has no tool for the model's native tool-call syntax to
/// end on, so the model can write it as text and keep inventing calls and
/// results until the CLI times out.
const TOOL_REPLY_SCHEMA: &str = r#"{"type":"object","minProperties":1,"properties":{"tool_calls":{"type":"array","minItems":1,"items":{"type":"object","properties":{"id":{"type":"string"},"function_name":{"type":"string"},"arguments":{"type":"object"}},"required":["id","function_name","arguments"]}},"content":{"type":"string"}}}"#;

/// Ends a prompt with tools. --json-schema makes Claude Code take the reply
/// through its StructuredOutput tool, and a reply written out as text instead
/// costs a second turn in which Claude Code tells the model to call the tool
/// and the model writes the whole reply again
const STRUCTURED_OUTPUT_REPLY: &str = "RESPONSE FORMAT: Reply by calling the StructuredOutput tool exactly once. Never write the reply as text.\n\
     To call tools, pass {\"tool_calls\": [{\"id\": \"c1\", \"function_name\": \"TOOL_NAME\", \"arguments\": {ARGS}}, {\"id\": \"c2\", \"function_name\": \"OTHER_TOOL\", \"arguments\": {ARGS2}}]}\n\
     Put ALL tool calls in ONE tool_calls array.\n\
     Conversation role and tool-result tags are input framing only. Never emit XML tool calls.\n\
     For your final answer, pass {\"content\": \"YOUR RESPONSE\"}\n\
     The requested answer format applies to the content string. If plain text is requested, do not wrap that text in Markdown code fences.\n\
     Do not mix both.\n";

/// The first message of a conversation. The system prompt goes separately,
/// through the session directory
fn build_prompt(request: &AiRequest) -> String {
    build_turns_with(request, STRUCTURED_OUTPUT_REPLY)
}

/// The `--effort` value for a per-stage effort. A stage that asks for high
/// gets the configured effort when that is higher still (xhigh, max) and
/// high otherwise, so that no mode runs its high stages below its others.
fn stage_effort(configured: Option<&str>, stage: Option<ReasoningEffort>) -> Option<String> {
    let configured = configured
        .map(str::trim)
        .filter(|effort| !effort.is_empty());
    match stage {
        Some(ReasoningEffort::Low) => Some("low".to_string()),
        Some(ReasoningEffort::Medium) => Some("medium".to_string()),
        Some(ReasoningEffort::High) => Some(
            configured
                .filter(|effort| {
                    !effort.eq_ignore_ascii_case("low") && !effort.eq_ignore_ascii_case("medium")
                })
                .unwrap_or("high")
                .to_string(),
        ),
        None => configured.map(str::to_string),
    }
}

/// Returns the argv passed to `claude` (the prompt goes on stdin). Extracted
/// so tests can assert that no tool survives.
pub fn build_claude_args(model: &str, effort: Option<&str>, has_tools: bool) -> Vec<String> {
    // Isolation arguments/settings verified with Claude Code 2.1.170,
    // --json-schema with 2.1.308, --exclude-dynamic-system-prompt-sections
    // with 2.1.323 and --append-system-prompt-file, passed in run_claude,
    // with 2.1.325
    let mut args = vec![
        "--print".to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--tools".to_string(),
        String::new(),
        "--disallowedTools".to_string(),
        "mcp__*".to_string(),
        "--strict-mcp-config".to_string(),
        "--mcp-config".to_string(),
        r#"{"mcpServers":{}}"#.to_string(),
        "--setting-sources".to_string(),
        String::new(),
        "--disable-slash-commands".to_string(),
        "--settings".to_string(),
        serde_json::json!({
            "verbose": false,
            "disableAllHooks": true,
            "autoMemoryEnabled": false,
            "claudeMdExcludes": ["**"],
        })
        .to_string(),
        // The working directory is part of the dynamic sections, and every
        // conversation has its own, so with them in the system prompt no two
        // conversations share a cached prefix
        "--exclude-dynamic-system-prompt-sections".to_string(),
        "--model".to_string(),
        model.to_string(),
    ];

    if let Some(effort) = effort {
        args.push("--effort".to_string());
        args.push(effort.to_string());
    }

    if has_tools {
        args.push("--json-schema".to_string());
        args.push(TOOL_REPLY_SCHEMA.to_string());
    }

    args
}

impl ClaudeCliProvider {
    async fn refuse_outdated(&self, binary: &std::ffi::OsStr) -> Result<(), ClaudeCliError> {
        let mut check = self.version.lock().await;
        match *check {
            VersionCheck::Passed => return Ok(()),
            VersionCheck::Unknown(due) if std::time::Instant::now() < due => return Ok(()),
            _ => {}
        }
        match probe_version(binary, VERSION_TIMEOUT).await {
            Probe::Current => {
                *check = VersionCheck::Passed;
                Ok(())
            }
            Probe::Outdated(found) => {
                *check = VersionCheck::NotAsked;
                Err(ClaudeCliError::TooOld { found })
            }
            Probe::Unknown => {
                *check = VersionCheck::Unknown(std::time::Instant::now() + VERSION_RETRY);
                Ok(())
            }
        }
    }

    async fn generate_content_with_binary(
        &self,
        request: AiRequest,
        binary: &std::ffi::OsStr,
        idle_timeout: Duration,
    ) -> Result<AiResponse> {
        let lineage = Lineage::of(&request, &self.model, self.effort.as_deref());
        if let Some(continuation) = self.sessions.find(&request, &lineage).await {
            let mut prompt = render_turns(&request.messages[continuation.known..]);
            prompt.push_str(xml_retry_note(&request).unwrap_or_default());
            if let Some(instruction) = format_instruction(&request) {
                prompt.push_str(&instruction);
                prompt.push('\n');
            }
            let turn = Turn {
                prompt,
                dir: Arc::clone(&continuation.session.dir),
                resume: Some((continuation.session.id.clone(), continuation.parent)),
            };
            match self
                .run_turn(&request, &lineage, turn, binary, idle_timeout)
                .await
            {
                Err(e) => match e.downcast::<ClaudeCliError>() {
                    Ok(ClaudeCliError::Cli(reason))
                        if reason.contains(LOST_SESSION) && !continuation.failed_before =>
                    {
                        self.sessions.mark_failed(continuation.parent);
                        return Err(ClaudeCliError::Resume(reason).into());
                    }
                    Ok(ClaudeCliError::Cli(reason)) if reason.contains(LOST_SESSION) => {
                        warn!(
                            "{}claude-cli could not resume its session again, starting over: {reason}",
                            crate::ai::get_log_prefix()
                        );
                        let parent = continuation.parent;
                        // Its directory then goes with the release forget
                        // waits for, not unawaited when this scope ends
                        drop(continuation);
                        self.sessions.forget(parent).await;
                    }
                    Ok(other) => return Err(other.into()),
                    Err(e) => return Err(e),
                },
                result => return result,
            }
        }
        let system = request.system.as_deref().map(render_system);
        let prefix = crate::ai::get_log_prefix();
        let dir = tokio::task::spawn_blocking(move || {
            crate::ai::LOG_CONTEXT.sync_scope(prefix, || SessionDir::new(system.as_deref()))
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        .map_err(ClaudeCliError::WorkingDirectory)?;
        let turn = Turn {
            prompt: build_prompt(&request),
            dir: Arc::new(dir),
            resume: None,
        };
        self.run_turn(&request, &lineage, turn, binary, idle_timeout)
            .await
    }

    async fn run_turn(
        &self,
        request: &AiRequest,
        lineage: &Lineage,
        turn: Turn,
        binary: &std::ffi::OsStr,
        idle_timeout: Duration,
    ) -> Result<AiResponse> {
        let dir = Arc::clone(&turn.dir);
        let result = self
            .run_claude(request, lineage, turn, binary, idle_timeout)
            .await;
        release_dir(dir).await;
        result
    }

    async fn run_claude(
        &self,
        request: &AiRequest,
        lineage: &Lineage,
        turn: Turn,
        binary: &std::ffi::OsStr,
        idle_timeout: Duration,
    ) -> Result<AiResponse> {
        debug!(
            "claude-cli prompt length: {} chars{}",
            turn.prompt.len(),
            if turn.resume.is_some() {
                ", resumed"
            } else {
                ""
            }
        );

        let has_tools = request.tools.as_ref().is_some_and(|t| !t.is_empty());
        let mut command = Command::new(binary);
        command
            .args(build_claude_args(
                &self.model,
                stage_effort(self.effort.as_deref(), request.reasoning_effort).as_deref(),
                has_tools,
            ))
            .current_dir(turn.dir.path())
            // A subscription login gets the one-hour cache, whose writes cost
            // twice the input rate against 1.25 times for five minutes, and a
            // conversation's next turn comes well within five minutes
            .env("FORCE_PROMPT_CACHING_5M", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = turn.dir.system_prompt() {
            command.arg("--append-system-prompt-file").arg(path);
        }
        if let Some((id, _)) = &turn.resume {
            command.args(["--resume", id, "--fork-session"]);
        }

        let child = spawn_cli(&mut command).map_err(|e| ClaudeCliError::Spawn(e.to_string()))?;

        // An idle deadline per CLI call — a hung claude process won't block
        // forever, while one that is still reporting progress runs as long as
        // the review takes. The write is inside it, so a prompt that cannot be
        // delivered is bounded the same way.
        let output = write_prompt_and_wait("claude-cli", child, turn.prompt, idle_timeout)
            .await
            .map_err(|e| match e {
                CliIoError::Write(e) => ClaudeCliError::Stdin(e.to_string()),
                CliIoError::Read(e) => ClaudeCliError::Wait(e.to_string()),
                CliIoError::Wait(e) => ClaudeCliError::Wait(e.to_string()),
                CliIoError::Idle(idle) => ClaudeCliError::Timeout(idle.after.as_secs()),
            })?;

        let stderr = log_and_redact_stderr("claude-cli", &output.stderr);
        let raw = String::from_utf8_lossy(&output.stdout);

        if !output.status.success() {
            // Claude Code can report the session it made, forked or new, in
            // the JSON it prints before a failing exit
            if let Some(id) = serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|outer| Some(outer["session_id"].as_str()?.to_string()))
            {
                let dir = Arc::clone(&turn.dir);
                self.sessions.discard(Session { id, dir }).await;
            }
            return Err(format_cli_exit_error(output.status, &raw, &stderr).into());
        }
        let outer = parse_cli_output(&raw)?;
        let answer = extract_cli_result(&outer, has_tools)
            .map_err(anyhow::Error::from)
            .and_then(|text| parse_inner_response("claude-cli", &text, parse_usage(&outer)));
        let made = outer["session_id"].as_str().map(|id| Session {
            id: id.to_string(),
            dir: turn.dir,
        });
        let response = match answer {
            Ok(response) => response,
            Err(e) => {
                // A fork of a kept session shares its directory, which stays
                if let Some(session) = made {
                    self.sessions.discard(session).await;
                }
                return Err(e);
            }
        };

        if let Some(session) = made {
            let parent = turn.resume.map(|(_, parent)| parent);
            let key = lineage.answered(&response.to_assistant_message());
            self.sessions.keep(key, session, parent).await;
        }
        Ok(response)
    }
}

#[async_trait]
impl AiProvider for ClaudeCliProvider {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        let binary = std::ffi::OsStr::new("claude");
        self.refuse_outdated(binary).await?;
        self.generate_content_with_binary(request, binary, IDLE_TIMEOUT)
            .await
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: self.model.clone(),
            context_window_size: context_window_for_model(&self.model),
        }
    }

    fn cache_identity(&self) -> String {
        // Responses produced with ambient tools/settings must not be replayed
        // for requests using the restricted completion profile.
        cache_identity_with(
            &self.model,
            &[
                ("effort", self.effort.as_deref()),
                ("completion_profile", Some("restricted-v2")),
            ],
        )
    }
}

fn parse_cli_output(raw: &str) -> Result<Value, ClaudeCliError> {
    serde_json::from_str(raw).map_err(|e| {
        let redacted = redact_secret(raw);
        ClaudeCliError::Parse(format!("{}\nRaw: {}", e, utf8_prefix(&redacted, 200)))
    })
}

/// Pick the context window to advertise for a given model name. The value is
/// currently metadata only (no consumer gates on it), so the mapping is coarse.
/// Opus 4.7 ships with a 1M window by default via Claude Code, and any model
/// can be selected with the `[1m]` suffix to opt into the 1M variant.
/// Verified against Claude Code 2.1.132 for opus-4-7, sonnet-4-6, sonnet-4-6[1m],
/// haiku-4-5.
fn context_window_for_model(model: &str) -> usize {
    if model.contains("[1m]") || model.contains("opus-4-7") {
        1_000_000
    } else {
        200_000
    }
}

fn parse_usage(outer: &Value) -> Option<AiUsage> {
    let u = &outer["usage"];
    if u.is_null() {
        return None;
    }
    let input = u["input_tokens"].as_u64().unwrap_or(0) as usize;
    let output = u["output_tokens"].as_u64().unwrap_or(0) as usize;
    let cache_read = u["cache_read_input_tokens"].as_u64().unwrap_or(0) as usize;
    let cache_write = u["cache_creation_input_tokens"].as_u64().unwrap_or(0) as usize;
    // input_tokens arrives without the cached prefix, so the two cache
    // counts fold back in here.  cached_tokens is a breakdown of
    // prompt_tokens, and a consumer subtracts it to get uncached input.
    let total_input = input + cache_read + cache_write;
    Some(AiUsage {
        prompt_tokens: total_input,
        completion_tokens: output,
        total_tokens: total_input + output,
        reasoning_tokens: None,
        cached_tokens: if cache_read > 0 {
            Some(cache_read)
        } else {
            None
        },
    })
}

#[cfg(all(test, unix))]
mod process_tests;

#[cfg(test)]
mod isolation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_version_is_three_numbers_at_the_start() {
        assert!(matches!(
            Version::parse("2.1.308 (Claude Code)\n"),
            Some(Version(2, 1, 308))
        ));
        for odd in ["2.1.308-beta", "v2.1.308", "2.1.308.1", "2.1", ""] {
            assert!(Version::parse(odd).is_none(), "{odd:?}");
        }
    }

    #[test]
    fn test_parse_error_preview_handles_multibyte_cutoff() {
        let raw = format!("{}🙂not-json", "a".repeat(199));

        let error = parse_cli_output(&raw).unwrap_err();

        assert!(matches!(&error, ClaudeCliError::Parse(_)));
        assert!(error.to_string().contains(&"a".repeat(199)));
    }

    #[test]
    fn test_claude_args_disable_every_tool() {
        let args = build_claude_args("sonnet", Some("high"), true);
        let tools = args.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(args[tools + 1], "");
        let denied = args.iter().position(|a| a == "--disallowedTools").unwrap();
        assert_eq!(args[denied + 1], "mcp__*");
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert!(args.contains(&"--print".to_string()));
    }

    #[test]
    fn test_claude_args_keep_the_system_prompt_the_same_in_every_directory() {
        let args = build_claude_args("sonnet", None, false);
        assert!(args.contains(&"--exclude-dynamic-system-prompt-sections".to_string()));
    }

    #[test]
    fn test_claude_args_schema_only_with_tools() {
        let with = build_claude_args("sonnet", None, true);
        let schema = with.iter().position(|a| a == "--json-schema").unwrap();
        let parsed: Value = serde_json::from_str(&with[schema + 1]).unwrap();
        assert!(parsed["properties"]["tool_calls"].is_object());
        assert!(parsed["properties"]["content"].is_object());
        let without = build_claude_args("sonnet", None, false);
        assert!(!without.contains(&"--json-schema".to_string()));
    }

    #[test]
    fn test_prompt_with_tools_asks_for_the_structured_output_tool() {
        let request = AiRequest {
            system: None,
            messages: vec![crate::ai::AiMessage {
                role: crate::ai::AiRole::User,
                content: Some("hi".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            tools: Some(vec![crate::ai::AiTool {
                name: "git_log".to_string(),
                description: "Show git log".to_string(),
                parameters: json!({"type": "object"}),
            }]),
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        };
        let prompt = build_prompt(&request);
        assert!(prompt.contains("StructuredOutput tool"));
        assert!(prompt.contains("tool_calls"));
        assert!(!prompt.contains("SINGLE valid JSON object"));
    }

    #[test]
    fn test_tool_reply_schema_rejects_empty_replies() {
        let schema: Value = serde_json::from_str(TOOL_REPLY_SCHEMA).unwrap();
        assert_eq!(schema["minProperties"], 1);
        assert_eq!(schema["properties"]["tool_calls"]["minItems"], 1);
    }

    #[test]
    fn test_extract_cli_result_prefers_structured_output() {
        // Envelope shape from Claude Code 2.1.308 with --json-schema
        let outer = json!({
            "is_error": false,
            "subtype": "success",
            "result": r#"{"content":"from result"}"#,
            "structured_output": {"tool_calls": [{"id": "1", "function_name": "git_grep", "arguments": {"pattern": "foo"}}]},
        });
        let text = extract_cli_result(&outer, true).unwrap();
        let response = parse_inner_response("claude-cli", &text, None).unwrap();
        let calls = response.tool_calls.unwrap();
        assert_eq!(calls[0].function_name, "git_grep");

        assert_eq!(
            extract_cli_result(&outer, false).unwrap(),
            r#"{"content":"from result"}"#
        );
    }

    #[test]
    fn test_extract_cli_result_rejects_an_empty_schema_reply() {
        let outer = json!({"is_error": false, "result": "  "});
        let error = extract_cli_result(&outer, true).unwrap_err();
        assert!(matches!(error, ClaudeCliError::EmptyReply));
        assert!(matches!(
            error.ai_error_class(),
            AiErrorClass::Transient { .. }
        ));
        assert_eq!(extract_cli_result(&outer, false).unwrap(), "");

        let fallback = json!({"is_error": false, "result": r#"{"content":"ok"}"#});
        assert_eq!(
            extract_cli_result(&fallback, true).unwrap(),
            r#"{"content":"ok"}"#
        );
    }

    #[test]
    fn test_parse_usage_folds_cache_counts_into_prompt_tokens() {
        let outer = serde_json::json!({
            "usage": {
                "input_tokens": 500,
                "output_tokens": 20,
                "cache_read_input_tokens": 19500,
                "cache_creation_input_tokens": 1000,
            }
        });

        let usage = parse_usage(&outer).unwrap();

        // Uncached input is prompt_tokens less the cached breakdown, so it
        // covers the fresh input and the prefix the model had to write.
        assert_eq!(usage.prompt_tokens, 21000);
        assert_eq!(usage.cached_tokens, Some(19500));
        assert_eq!(usage.total_tokens, 21020);
    }

    #[test]
    fn test_parse_usage_without_a_cache_read_reports_no_cached_tokens() {
        let outer = serde_json::json!({
            "usage": {
                "input_tokens": 500,
                "output_tokens": 20,
            }
        });

        let usage = parse_usage(&outer).unwrap();

        assert_eq!(usage.prompt_tokens, 500);
        assert_eq!(usage.cached_tokens, None);
    }

    #[test]
    fn test_log_and_redact_stderr_strips_secrets() {
        let raw_stderr =
            b"Error connecting to https://user:pass@host/v1?key=sk-secret token=tok-123\n";
        let redacted = log_and_redact_stderr("claude-cli", raw_stderr);
        assert_eq!(
            redacted,
            "Error connecting to https://[REDACTED]:[REDACTED]@host/v1?key=[REDACTED] token=[REDACTED]"
        );
        assert!(!redacted.contains("sk-secret"));
        assert!(!redacted.contains("tok-123"));
        assert!(!redacted.contains("user:pass"));
    }

    #[test]
    fn test_cli_error_redacts_secrets_in_json_and_raw_output() {
        let err_parse =
            parse_cli_output("not-json https://user:pass@host?key=sk-secret token=tok-123")
                .unwrap_err()
                .to_string();
        assert!(err_parse.contains("https://[REDACTED]:[REDACTED]@host?key=[REDACTED]"));
        assert!(err_parse.contains("token=[REDACTED]"));
        assert!(!err_parse.contains("sk-secret"));
        assert!(!err_parse.contains("tok-123"));
        assert!(!err_parse.contains("user:pass"));

        let outer_err = json!({
            "is_error": true,
            "result": "upstream failed at https://user:pass@host with key=sk-secret and token=tok-123"
        });
        let err_result = extract_cli_result(&outer_err, false)
            .unwrap_err()
            .to_string();
        assert!(err_result.contains("https://[REDACTED]:[REDACTED]@host"));
        assert!(err_result.contains("key=[REDACTED]"));
        assert!(err_result.contains("token=[REDACTED]"));
        assert!(!err_result.contains("sk-secret"));
        assert!(!err_result.contains("tok-123"));
        assert!(!err_result.contains("user:pass"));

        let err_exit_json =
            format_cli_exit_error("exit status: 1", &outer_err.to_string(), "ignored stderr")
                .to_string();
        assert!(err_exit_json.contains("https://[REDACTED]:[REDACTED]@host"));
        assert!(err_exit_json.contains("key=[REDACTED]"));
        assert!(err_exit_json.contains("token=[REDACTED]"));
        assert!(!err_exit_json.contains("sk-secret"));
        assert!(!err_exit_json.contains("tok-123"));
        assert!(!err_exit_json.contains("user:pass"));
    }
}
