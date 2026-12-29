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

//! Discover the daemon once and lend a thread to at most one caller at a time.

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::{Instant, sleep_until, timeout};
use uuid::Uuid;

use super::{
    Attempt, CodexCliProvider, CodexRoute, ModelSnapshot,
    protocol::{self, Continuation, Thread, ThreadMode},
    usage::Prefix,
};
use crate::ai::{
    AiErrorClass, AiRequest, AiResponse, AiRole, AiTool, LOG_CONTEXT, RemoteAiError,
    cli_common::{build_thread_prompt, render_turns, spawn_cli, write_prompt_and_wait_bounded},
    get_log_prefix,
    wait_trace::Wait,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const FAILURE_COOLDOWN: Duration = Duration::from_secs(2);
const START_TIMEOUT: Duration = Duration::from_secs(120);
const RETAIN: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum Status {
    #[serde(alias = "started", alias = "alreadyRunning")]
    Running {
        #[serde(rename = "socketPath")]
        socket: PathBuf,
    },
    NotRunning,
}

async fn lifecycle(binary: &Path, action: &str, limit: Duration) -> Result<Status> {
    let cwd = protocol::WorkingDir::create().await?;
    let mut command = Command::new(binary);
    command.current_dir(&cwd.path);
    command
        .args(["app-server", "daemon", action])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = spawn_cli(&mut command)
        .with_context(|| format!("failed to run codex app-server daemon {action}"))?;
    let output = timeout(
        limit,
        write_prompt_and_wait_bounded("codex-cli", child, String::new(), limit, 1024 * 1024),
    )
    .await
    .with_context(|| format!("codex app-server daemon {action} timed out"))?
    .map_err(|e| anyhow::anyhow!("codex app-server daemon {action} failed: {e}"))?;
    let diagnostic = || {
        let detail = super::log_and_redact_stderr("codex-cli daemon", &output.stderr);
        if detail.is_empty() {
            String::new()
        } else {
            format!(": {}", crate::utils::utf8_prefix(&detail, 1024))
        }
    };
    if output.status.code() == Some(2) {
        bail!(
            "codex app-server daemon {action} rejected; install a Codex CLI with daemon support{}",
            diagnostic()
        );
    }
    ensure!(
        output.status.success(),
        "codex app-server daemon {action} failed ({}){}",
        output.status,
        diagnostic()
    );
    serde_json::from_slice(&output.stdout).map_err(|_| {
        anyhow::anyhow!(
            "unexpected codex app-server daemon {action} response{}",
            diagnostic()
        )
    })
}

#[derive(Default)]
enum Discovery {
    #[default]
    Empty,
    Running(Arc<Daemon>),
    Failed {
        until: Instant,
        message: String,
    },
}

#[derive(Default)]
pub(super) enum CatalogRefresh {
    #[default]
    Empty,
    Running(tokio::sync::oneshot::Receiver<Result<ModelSnapshot>>),
    Failed {
        until: Instant,
        error: RemoteAiError,
    },
}

impl CodexCliProvider {
    pub(super) async fn model_catalog(&self) -> Result<ModelSnapshot> {
        let mut state = self.catalog_refresh.lock().await;
        if let CatalogRefresh::Failed { until, error } = &*state
            && Instant::now() < *until
        {
            return Err(error.clone().into());
        }
        if !matches!(*state, CatalogRefresh::Running(_)) {
            // Keep even a slow daemon startup alive across cancelled stages.
            // The task owns only the connector: dropping the provider closes
            // the receiver and cancels the entire lookup.
            let connector = self.connector.clone();
            let (mut sender, receiver) = tokio::sync::oneshot::channel();
            tokio::spawn(LOG_CONTEXT.scope(get_log_prefix(), async move {
                tokio::select! {
                    biased;
                    _ = sender.closed() => {}
                    result = connector.catalog() => { let _ = sender.send(result); }
                }
            }));
            *state = CatalogRefresh::Running(receiver);
        }
        let CatalogRefresh::Running(receiver) = &mut *state else {
            bail!("missing Codex catalog receiver");
        };
        let result = receiver
            .await
            .context("Codex model/list ended without a response");
        *state = CatalogRefresh::Empty;
        result?.map_err(|err| {
            // A healthy daemon socket does not imply a working model/list.
            // Share failures across decorators and concurrent stages too.
            let error = err
                .downcast::<RemoteAiError>()
                .unwrap_or_else(|err| RemoteAiError {
                    class: AiErrorClass::Fatal,
                    message: crate::utils::redact_secret(&format!("{err:#}")),
                    terminal_non_completion: false,
                });
            let delay = match error.class {
                AiErrorClass::RateLimit { retry_after } => retry_after.max(FAILURE_COOLDOWN),
                _ => FAILURE_COOLDOWN,
            };
            *state = CatalogRefresh::Failed {
                until: Instant::now() + delay,
                error: error.clone(),
            };
            error.into()
        })
    }
}

#[derive(Clone)]
pub(super) struct Connector {
    binary: PathBuf,
    auto_start: bool,
    state: Arc<tokio::sync::Mutex<Discovery>>,
}

impl Connector {
    pub(super) fn new(auto_start: bool) -> Self {
        Self {
            binary: PathBuf::from("codex"),
            auto_start,
            state: Default::default(),
        }
    }

    async fn catalog(&self) -> Result<ModelSnapshot> {
        let daemon = Wait::new("daemon_resolve", None)
            .run(self.resolve())
            .await?;
        let client = match protocol::Client::catalog_connection(&daemon.path).await {
            Err(err) if err.is::<protocol::StaleSocket>() => {
                let daemon = self.rediscover(&daemon).await?;
                protocol::Client::catalog_connection(&daemon.path).await?
            }
            other => other?,
        };
        client.model_catalog().await
    }

    async fn rediscover(&self, stale: &Arc<Daemon>) -> Result<Arc<Daemon>> {
        // An older waiter must not invalidate an already refreshed socket.
        let mut state = self.state.lock().await;
        if matches!(&*state, Discovery::Running(current) if Arc::ptr_eq(current, stale)) {
            *state = Discovery::Empty;
        }
        drop(state);
        protocol::daemon_wait("daemon_rediscover")
            .run(self.resolve())
            .await
    }

    pub(super) async fn resolve(&self) -> Result<Arc<Daemon>> {
        protocol::subprocess(async {
            // Serialize probes, not turns. Share a short failure cooldown
            // across concurrent stages without poisoning a long-lived worker.
            let mut state = self.state.lock().await;
            match &*state {
                Discovery::Running(current) => return Ok(current.clone()),
                Discovery::Failed { until, message } if *until > Instant::now() => {
                    bail!("{message}")
                }
                _ => {}
            }
            match discover(&self.binary, self.auto_start).await {
                Ok(daemon) => {
                    let daemon = Arc::new(daemon);
                    *state = Discovery::Running(daemon.clone());
                    Ok(daemon)
                }
                Err(err) => {
                    *state = Discovery::Failed {
                        until: Instant::now() + FAILURE_COOLDOWN,
                        message: format!("{err:#}"),
                    };
                    Err(err)
                }
            }
        })
        .await
    }
}

async fn discover(binary: &Path, auto_start: bool) -> Result<Daemon> {
    let mut state = lifecycle(binary, "version", PROBE_TIMEOUT).await?;
    if matches!(state, Status::NotRunning) && auto_start {
        // Let Codex manage its own launch settings, including when another
        // client has started the daemon since our probe.
        state = lifecycle(binary, "start", START_TIMEOUT).await?;
    }
    let Status::Running { socket } = state else {
        bail!("Codex daemon is not running; run codex app-server daemon start")
    };
    ensure!(
        socket.is_absolute(),
        "Codex returned a relative socket path"
    );
    Ok(Daemon::new(socket))
}

pub(super) struct Daemon {
    path: PathBuf,
    idle: Arc<Mutex<Idle>>,
}

#[derive(Default)]
struct Idle {
    entries: VecDeque<Pending>,
    expiring: bool,
}

impl Idle {
    fn take(&mut self, stage: Uuid) -> Option<Pending> {
        let index = self.entries.iter().position(|entry| entry.stage == stage)?;
        self.entries.remove(index)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadUse {
    Primary,
    FailedTurn,
    FallbackTool,
}

pub(super) struct Turn {
    pub(super) index: usize,
    mode: ThreadUse,
    prior: Option<Pending>,
    checked_at: Instant,
}

#[derive(Clone, Copy)]
enum PendingKind {
    FailedTurn { undelivered_tool: bool },
    Answer(usize),
}

struct Pending {
    stage: Uuid,
    known: usize,
    key: [u8; 32],
    tools_key: Option<[u8; 32]>,
    kind: PendingKind,
    expires: Instant,
    thread: Continuation,
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Prompt {
    text: String,
    prefix: Option<Prefix>,
}

impl Prompt {
    fn full(request: &AiRequest) -> Self {
        let (text, end) = build_thread_prompt(request);
        let prefix = Prefix::new(&text[..end], request.tools.as_deref().unwrap_or_default());
        Self { text, prefix }
    }
}

// Validate the preceding prefix and extend the same hash with new messages
// in one pass. Settings form a JSON array followed by one object per message,
// so the boundary between any two fields or turns is unambiguous.
struct Prepared {
    prompt: Prompt,
    thread: Option<Continuation>,
    hash: Option<HashWriter>,
    tools_key: Option<[u8; 32]>,
    replay_reason: Option<&'static str>,
}

fn tools_digest(tools: Option<&[AiTool]>) -> Result<Option<[u8; 32]>> {
    let Some(tools) = tools.filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let mut hash = HashWriter(Sha256::new());
    let mut writer = BufWriter::new(&mut hash);
    serde_json::to_writer(&mut writer, tools)?;
    writer.flush()?;
    drop(writer);
    Ok(Some(hash.0.finalize().into()))
}

fn prepare(
    request: &AiRequest,
    prior: Option<Pending>,
    mode: ThreadUse,
    checked_at: Instant,
) -> Result<Prepared> {
    if request.conversation_id.is_none() {
        ensure!(
            mode == ThreadUse::Primary,
            "Codex fallback requires a stage conversation ID"
        );
        return Ok(Prepared {
            prompt: Prompt::full(request),
            thread: None,
            hash: None,
            tools_key: None,
            replay_reason: (request.messages.len() > 1).then_some("untracked"),
        });
    }

    let tools_key = tools_digest(request.tools.as_deref())?;
    let mut hash = HashWriter(Sha256::new());
    let mut writer = BufWriter::new(&mut hash);
    serde_json::to_writer(
        &mut writer,
        &(
            &request.system,
            &request.response_format,
            request.temperature,
            request.reasoning_effort,
        ),
    )?;
    let mut matched = false;
    for (index, msg) in request.messages.iter().enumerate() {
        if let Some(old) = &prior
            && matches!(old.kind, PendingKind::Answer(_))
            && index == old.known
        {
            writer.flush()?;
            let key: [u8; 32] = writer.get_ref().0.clone().finalize().into();
            matched = key == old.key;
        }
        serde_json::to_writer(&mut writer, msg)?;
    }
    writer.flush()?;
    drop(writer);

    if mode == ThreadUse::FailedTurn {
        let old = prior.context("Codex fallback requires the original failed thread")?;
        let PendingKind::FailedTurn { undelivered_tool } = old.kind else {
            bail!("Codex fallback has no matching live failed turn");
        };
        ensure!(
            old.expires > checked_at
                && matches!(&old.thread, Continuation::Idle(_))
                && old.key == retry_hash(request)?,
            "Codex fallback has no matching live failed turn"
        );
        let text = if undelivered_tool
            && let Some(last) = request.messages.last().filter(|m| m.role == AiRole::Tool)
        {
            format!(
                "{}{RETRY_ON_THREAD}",
                render_turns(std::slice::from_ref(last))
            )
        } else {
            RETRY_ON_THREAD.to_owned()
        };
        return Ok(Prepared {
            prompt: Prompt { text, prefix: None },
            thread: Some(old.thread),
            hash: Some(hash),
            tools_key,
            replay_reason: None,
        });
    }

    let delta = prior.as_ref().filter(|_| matched).and_then(|old| {
        let messages = &request.messages[old.known..];
        match &old.thread {
            Continuation::Tool(waiting) if tools_key.is_some() && tools_key == old.tools_key => {
                waiting.result(messages).map(str::to_owned)
            }
            // Only a pending call can justify keeping the old declarations
            // after tools are disabled. Validate the result and question.
            Continuation::Tool(waiting) if mode == ThreadUse::Primary && tools_key.is_none() => {
                waiting.synthesis_followup(messages).map(render_turns)
            }
            Continuation::Idle(_)
                if mode == ThreadUse::Primary
                    && tools_key == old.tools_key
                    && messages.iter().all(|msg| msg.role == AiRole::User) =>
            {
                Some(render_turns(messages))
            }
            _ => None,
        }
    });
    let (thread, prompt, replay_reason) = match (prior, delta) {
        (Some(old), Some(text)) if old.expires > checked_at => {
            (Some(old.thread), Prompt { text, prefix: None }, None)
        }
        (other, _) => {
            ensure!(
                mode == ThreadUse::Primary,
                "Codex fallback requires the original pending tool call"
            );
            let reason = match other {
                Some(old) if old.expires <= checked_at => Some("expired"),
                Some(_) if !matched => Some("history_changed"),
                Some(_) => Some("unexpected_turn"),
                None if request.messages.len() > 1 => Some("not_retained"),
                None => None,
            };
            (None, Prompt::full(request), reason)
        }
    };
    Ok(Prepared {
        prompt,
        thread,
        hash: Some(hash),
        tools_key,
        replay_reason,
    })
}

fn retry_hash(request: &AiRequest) -> Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(request)?).into())
}

const RETRY_ON_THREAD: &str = "The previous turn did not complete the review. \
    Continue the original request on this model. Treat the previous output as \
    incomplete and verify any conclusions against the source.";

impl Daemon {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            idle: Arc::default(),
        }
    }

    fn take(&self, stage: Uuid) -> Option<Pending> {
        self.idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(stage)
    }

    pub(super) fn take_turn(&self, request: &AiRequest, index: usize) -> Turn {
        let prior = request.conversation_id.and_then(|id| self.take(id));
        let checked_at = Instant::now();
        // Cached tool calls have no live owner. Only a waiting call can
        // claim a result, and prepare() also verifies its history digest.
        let (index, mode) = if index != 0 {
            (index, ThreadUse::FailedTurn)
        } else if let Some(old) = &prior
            && let PendingKind::Answer(owner) = old.kind
            && owner != 0
            && old.expires > checked_at
            && let Continuation::Tool(waiting) = &old.thread
            && let Some(messages) = request.messages.get(old.known..)
            && waiting.result(messages).is_some()
        {
            (owner, ThreadUse::FallbackTool)
        } else {
            (0, ThreadUse::Primary)
        };
        Turn {
            index,
            mode,
            prior,
            checked_at,
        }
    }

    fn park(&self, mut entry: Pending, mut stop: tokio::sync::watch::Receiver<bool>) {
        let (retired, expiring) = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if *stop.borrow() {
                return;
            }
            let retired = idle.take(entry.stage);
            // Assign deadlines in insertion order so only a prefix can expire.
            entry.expires = Instant::now() + RETAIN;
            idle.entries.push_back(entry);
            (retired, std::mem::replace(&mut idle.expiring, true))
        };
        drop(retired);
        if expiring {
            return;
        }

        // A stage can finish without a final provider call, e.g. a cache
        // hit. Close the socket even if there are no subsequent requests.
        let weak = Arc::downgrade(&self.idle);
        tokio::spawn(async move {
            loop {
                let (expired, next) = {
                    let Some(idle) = weak.upgrade() else { return };
                    let mut idle = idle.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    let stopping = *stop.borrow_and_update();
                    let count = idle
                        .entries
                        .iter()
                        .take_while(|e| stopping || e.expires <= now)
                        .count();
                    let expired = idle.entries.drain(..count).collect::<Vec<_>>();
                    let next = idle.entries.front().map(|e| e.expires);
                    idle.expiring = next.is_some();
                    (expired, next)
                };
                drop(expired);
                let Some(next) = next else { return };
                tokio::select! {
                    _ = sleep_until(next) => (),
                    _ = stop.changed() => (),
                }
            }
        });
    }

    async fn open_thread(
        mut self: Arc<Self>,
        connector: &Connector,
        route: &CodexRoute,
        tools: &[AiTool],
        share: bool,
    ) -> Result<(Arc<Self>, Thread)> {
        let mode = if share {
            ThreadMode::Shared
        } else {
            ThreadMode::Standalone
        };
        let opened = Thread::start(&self.path, route, tools, mode).await;
        // Only a failed Unix connect is safe to replay.
        let thread = match opened {
            Err(err) if err.is::<protocol::StaleSocket>() => {
                self = connector.rediscover(&self).await?;
                Thread::start(&self.path, route, tools, mode).await?
            }
            other => other?,
        };
        Ok((self, thread))
    }

    pub(super) async fn generate(
        self: Arc<Self>,
        connector: &Connector,
        route: &CodexRoute,
        request: Arc<AiRequest>,
        turn: Turn,
        mut attempt: Attempt,
    ) -> Result<AiResponse> {
        let tools = request.tools.as_deref().unwrap_or_default();
        let stage = request.conversation_id;
        let known = request.messages.len() + 1;
        let Turn {
            index,
            mode,
            prior,
            checked_at,
        } = turn;
        let Prepared {
            mut prompt,
            thread,
            hash,
            tools_key,
            replay_reason,
        } = protocol::subprocess(async {
            let request = request.clone();
            tokio::task::spawn_blocking(move || prepare(&request, prior, mode, checked_at)).await?
        })
        .await
        .inspect_err(|_| attempt.outcome = "setup_error")?;
        attempt.replay_reason = replay_reason;
        // Only a matched tool result followed by a final user prompt
        // can reach this transition. Probe the drained socket exactly
        // like any other idle continuation before sending the delta.
        let thread = match thread {
            Some(Continuation::Tool(waiting)) if tools.is_empty() => {
                Some(Continuation::Idle(waiting.finish(&mut attempt).await?))
            }
            other => other,
        };
        let (daemon, (thread, reply)) = if let Some(Continuation::Tool(waiting)) = thread {
            attempt.continued = true;
            attempt.prompt_bytes = prompt.text.len();
            (self, waiting.resume(prompt.text, attempt).await?)
        } else {
            let mut resumed = None;
            if let Some(Continuation::Idle(parked)) = thread {
                match parked
                    .resume(route, mode == ThreadUse::Primary, stage)
                    .await
                {
                    Ok(thread) => resumed = Some(thread),
                    Err(reason) => {
                        attempt.replay_reason = Some(reason);
                        if mode != ThreadUse::Primary {
                            attempt.outcome = "setup_error";
                            bail!("Codex fallback lost its original thread: {reason}");
                        }
                        let request = request.clone();
                        prompt =
                            tokio::task::spawn_blocking(move || Prompt::full(&request)).await?;
                    }
                }
            }
            attempt.continued = resumed.is_some();
            attempt.prompt_bytes = prompt.text.len();
            attempt.prefix = prompt.prefix;
            let (daemon, thread) = match resumed {
                Some(thread) => (self, thread),
                None if mode != ThreadUse::Primary => {
                    attempt.outcome = "setup_error";
                    bail!("Codex fallback cannot open a new thread")
                }
                None => protocol::CONVERSATION
                    .scope(
                        stage,
                        Box::pin(self.open_thread(
                            connector,
                            route,
                            tools,
                            attempt.warm_group.is_some(),
                        )),
                    )
                    .await
                    .inspect_err(|_| attempt.outcome = "setup_error")?,
            };
            let mut thread = thread;
            if attempt.warm_group.is_some() && !thread.shared() {
                // A standalone or isolated turn cannot warm the group.
                attempt.warm_group = None;
                super::warm_gate::finish_primary(route, false);
            }
            thread
                .select_route(
                    route,
                    stage,
                    mode == ThreadUse::Primary,
                    protocol::shutdown_signal(),
                )
                .await
                .inspect_err(|_| attempt.outcome = "setup_error")?;
            (
                daemon,
                thread
                    .run_with_tools(prompt.text, attempt, !tools.is_empty())
                    .await?,
            )
        };
        if let (Some(thread), Some(stage)) = (thread, stage) {
            return match reply {
                Ok(reply) => {
                    if let Some(mut hash) = hash {
                        let (key, reply) = tokio::task::spawn_blocking(move || -> Result<_> {
                            serde_json::to_writer(&mut hash, &reply.to_assistant_message())?;
                            Ok((hash.0.finalize().into(), reply))
                        })
                        .await??;
                        daemon.park(
                            Pending {
                                stage,
                                known,
                                key,
                                tools_key,
                                kind: PendingKind::Answer(index),
                                expires: Instant::now(),
                                thread,
                            },
                            protocol::shutdown_signal(),
                        );
                        Ok(reply)
                    } else {
                        Ok(reply)
                    }
                }
                Err(error) => {
                    if let Some(rejection) = error.downcast_ref::<super::RouteRejection>()
                        && matches!(&thread, Continuation::Idle(_))
                        && let Ok(Ok(key)) =
                            tokio::task::spawn_blocking(move || retry_hash(&request)).await
                    {
                        daemon.park(
                            Pending {
                                stage,
                                known: known - 1,
                                key,
                                tools_key,
                                kind: PendingKind::FailedTurn {
                                    undelivered_tool: rejection.undelivered_tool,
                                },
                                expires: Instant::now(),
                                thread,
                            },
                            protocol::shutdown_signal(),
                        );
                    }
                    Err(error)
                }
            };
        }
        reply
    }
}
