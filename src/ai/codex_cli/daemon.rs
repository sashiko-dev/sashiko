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
    Attempt, CodexCliProvider, CodexRoute, ModelCatalog,
    protocol::{self, Thread},
};
use crate::ai::{
    AiRequest, AiResponse, AiRole, LOG_CONTEXT,
    cli_common::{build_thread_prompt, render_turns, spawn_cli, write_prompt_and_wait_bounded},
    get_log_prefix,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const START_TIMEOUT: Duration = Duration::from_secs(120);
const RETAIN: Duration = Duration::from_secs(60);
const MAX_IDLE: usize = 256;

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

impl CodexCliProvider {
    pub(super) async fn model_catalog(&self) -> Result<ModelCatalog> {
        let mut pending = self.catalog_refresh.lock().await;
        if pending.is_none() {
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
            *pending = Some(receiver);
        }
        let receiver = pending.as_mut().context("missing Codex catalog receiver")?;
        let result = receiver.await;
        *pending = None;
        result.context("Codex model/list ended without a response")?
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

    async fn catalog(&self) -> Result<ModelCatalog> {
        let daemon = self.resolve().await?;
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
        self.resolve().await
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
                        until: Instant::now() + Duration::from_secs(2),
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

struct Pending {
    stage: Uuid,
    known: usize,
    key: [u8; 32],
    expires: Instant,
    thread: Thread,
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

// Validate the preceding prefix and extend the same hash with new messages
// in one pass. Settings form a JSON array followed by one object per message,
// so the boundary between any two fields or turns is unambiguous.
struct Prepared {
    prompt: String,
    thread: Option<Thread>,
    hash: Option<HashWriter>,
    replay_reason: Option<&'static str>,
}

fn prepare(request: &AiRequest, prior: Option<Pending>, track: bool) -> Result<Prepared> {
    if !track {
        return Ok(Prepared {
            prompt: build_thread_prompt(request),
            thread: None,
            hash: None,
            replay_reason: (request.messages.len() > 1).then_some("untracked"),
        });
    }

    let mut hash = HashWriter(Sha256::new());
    let mut writer = BufWriter::new(&mut hash);
    serde_json::to_writer(
        &mut writer,
        &(
            &request.system,
            &request.tools,
            &request.response_format,
            request.temperature,
            request.reasoning_effort,
        ),
    )?;
    let mut matched = false;
    for (index, msg) in request.messages.iter().enumerate() {
        if let Some(old) = &prior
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

    let (thread, prompt, replay_reason) = match prior {
        Some(old)
            if matched
                && old.expires > Instant::now()
                && request.messages[old.known..]
                    .iter()
                    .all(|msg| matches!(msg.role, AiRole::User | AiRole::Tool)) =>
        {
            (
                Some(old.thread),
                render_turns(&request.messages[old.known..]),
                None,
            )
        }
        other => {
            let reason = match other {
                Some(old) if old.expires <= Instant::now() => Some("expired"),
                Some(_) if !matched => Some("history_changed"),
                Some(_) => Some("unexpected_turn"),
                None if request.messages.len() > 1 => Some("not_retained"),
                None => None,
            };
            (None, build_thread_prompt(request), reason)
        }
    };
    Ok(Prepared {
        prompt,
        thread,
        hash: Some(hash),
        replay_reason,
    })
}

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

    fn park(&self, stage: Uuid, known: usize, key: [u8; 32], thread: Thread) {
        let (retired, expiring) = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            let retired = idle.take(stage).or_else(|| {
                if idle.entries.len() >= MAX_IDLE {
                    idle.entries.pop_front()
                } else {
                    None
                }
            });
            // Assign deadlines in insertion order so only a prefix can expire.
            idle.entries.push_back(Pending {
                stage,
                known,
                key,
                expires: Instant::now() + RETAIN,
                thread,
            });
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
                    let count = idle.entries.iter().take_while(|e| e.expires <= now).count();
                    let expired = idle.entries.drain(..count).collect::<Vec<_>>();
                    let next = idle.entries.front().map(|e| e.expires);
                    idle.expiring = next.is_some();
                    (expired, next)
                };
                drop(expired);
                let Some(next) = next else { return };
                sleep_until(next).await;
            }
        });
    }

    async fn open_thread(
        mut self: Arc<Self>,
        connector: &Connector,
        route: &CodexRoute,
        tools: bool,
    ) -> Result<(Arc<Self>, Thread)> {
        let opened = Thread::start(&self.path, route, tools).await;
        // Only a failed Unix connect is safe to replay.
        let thread = match opened {
            Err(err) if err.is::<protocol::StaleSocket>() => {
                self = connector.rediscover(&self).await?;
                Thread::start(&self.path, route, tools).await?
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
        rejected: Option<Arc<Vec<(String, String)>>>,
    ) -> Result<AiResponse> {
        let mut attempt = Attempt::new(route, &request);
        let tools = request
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty());
        let stage = request.conversation_id;
        let known = request.messages.len() + 1;
        let retry = rejected.is_some();
        let prior = if !retry {
            stage.and_then(|id| self.take(id))
        } else {
            None
        };
        // Reconstruct the complete request for another model. Its thread
        // must never replace the primary's continuation for this stage.
        let Prepared {
            mut prompt,
            mut thread,
            hash,
            replay_reason,
        } = protocol::subprocess(async {
            let request = request.clone();
            tokio::task::spawn_blocking(move || {
                if let Some(rejected) = rejected {
                    return Ok(Prepared {
                        prompt: super::retry_prompt(&build_thread_prompt(&request), &rejected),
                        thread: None,
                        hash: None,
                        replay_reason: Some("fallback"),
                    });
                }
                prepare(&request, prior, tools && stage.is_some())
            })
            .await?
        })
        .await?;
        attempt.replay_reason = replay_reason;
        if thread.as_mut().is_some_and(|t| !t.can_resume()) {
            attempt.replay_reason = Some("socket_not_idle");
            thread = None;
            prompt = tokio::task::spawn_blocking(move || build_thread_prompt(&request)).await?;
        }
        attempt.continued = thread.is_some();
        let (daemon, thread) = match thread {
            Some(thread) => (self, thread),
            None => self
                .open_thread(connector, route, tools)
                .await
                .inspect_err(|_| attempt.outcome = "setup_error")?,
        };
        attempt.prompt_bytes = prompt.len();
        let (thread, reply) = thread.run(prompt, attempt).await?;
        if thread.reusable
            && reply.usage.is_some()
            && let (Some(stage), Some(mut hash)) = (stage, hash)
        {
            let (key, reply) = tokio::task::spawn_blocking(move || -> Result<_> {
                serde_json::to_writer(&mut hash, &reply.to_assistant_message())?;
                Ok((hash.0.finalize().into(), reply))
            })
            .await??;
            daemon.park(stage, known, key, thread);
            return Ok(reply);
        }
        Ok(reply)
    }
}
