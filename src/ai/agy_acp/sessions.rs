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

use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, instrument::WithSubscriber};
use uuid::Uuid;

use super::{Config, check_reply};
use crate::ai::{
    AiErrorClass, AiRequest, AiResponse, acp,
    agent_tools::{ENDPOINT, Endpoint},
    classify_ai_error,
    cli_common::render_turns,
    conversation::{Checkpoint, digest},
};

#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<Uuid, Arc<Slot>>>);

struct Slot {
    stop: CancellationToken,
    state: tokio::sync::Mutex<State>,
}

#[derive(Default)]
enum State {
    #[default]
    Fresh,
    Pending {
        native: Native,
        request: [u8; 32],
        messages: usize,
    },
    Ready {
        native: Native,
        checkpoint: Checkpoint,
    },
    Failed,
}

struct Native {
    key: Key,
    channel: mpsc::Sender<acp::Followup>,
    task: tokio::task::JoinHandle<()>,
}

impl Native {
    async fn finish(self) {
        // A completed failed turn can leave the actor waiting for input.
        // Closing its channel lets it reap the child before a retry can
        // expose the same tool endpoint to another agent.
        drop(self.channel);
        let _ = self.task.await;
    }
}

struct Key {
    config: [u8; 32],
    tools: [u8; 32],
    endpoint: Option<Endpoint>,
}

impl Key {
    fn new(request: &AiRequest) -> Result<Self> {
        Ok(Self {
            config: digest(&(
                &request.system,
                request.temperature,
                &request.response_format,
                request.reasoning_effort,
            ))?,
            tools: digest(&request.tools)?,
            endpoint: ENDPOINT.try_with(Clone::clone).ok(),
        })
    }

    fn validate(&self, request: &AiRequest) -> Result<()> {
        let next = Self::new(request)?;
        ensure!(
            self.config == next.config,
            "ACP continuation configuration changed"
        );
        if request
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        {
            ensure!(
                self.tools == next.tools && self.endpoint == next.endpoint,
                "ACP continuation tool configuration changed"
            );
        }
        Ok(())
    }
}

struct Cancel(Option<CancellationToken>);
impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop.cancel();
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Sessions {
    pub async fn generate(&self, config: &Config, request: AiRequest) -> Result<AiResponse> {
        acp::ensure_running()?;
        let id = request
            .conversation_id
            .context("missing ACP conversation ID")?;
        let slot = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_insert_with(|| {
                Arc::new(Slot {
                    stop: CancellationToken::new(),
                    state: Default::default(),
                })
            })
            .clone();
        let mut state = slot.state.lock().await;
        acp::ensure_running()?;
        ensure!(!slot.stop.is_cancelled(), "ACP conversation ended");
        let mut cancel = Cancel(Some(slot.stop.clone()));
        let prior = std::mem::replace(&mut *state, State::Failed);
        let (native, response) = match prior {
            State::Fresh => {
                let key = Key::new(&request)?;
                start(config.clone(), request.clone(), &slot.stop, key)
            }
            State::Ready { native, checkpoint } => {
                native.key.validate(&request)?;
                let mut prompt = render_turns(checkpoint.suffix(&request)?);
                if request.tools.as_ref().is_none_or(Vec::is_empty) {
                    prompt.push_str("\nNo tools are available. Return the final answer now.\n");
                }
                tracing::trace!(target: "sashiko::ai::acp_events", conversation = %id,
                    acknowledged_messages = checkpoint.messages,
                    new_messages = request.messages.len() - checkpoint.messages,
                    prompt_bytes = prompt.len(), "acp_event continue");
                let (reply, response) = oneshot::channel();
                let at = tokio::time::Instant::now()
                    .checked_add(config.timeout)
                    .context("invalid ACP timeout")?;
                // If the actor disconnected while idle, dropping the unsent
                // followup closes its reply. The common response path below
                // classifies that disconnect and releases the failed slot.
                let _ = native
                    .channel
                    .send(acp::Followup {
                        prompt,
                        deadline: (at, acp::AcpError::fatal("ACP continuation timed out")),
                        reply,
                    })
                    .await;
                (native, response)
            }
            State::Pending { .. } => anyhow::bail!("ACP turn requires a history checkpoint"),
            State::Failed => anyhow::bail!("ACP failed turn cannot be replayed"),
        };
        let reply = tokio::select! {
            biased;
            _ = acp::SHUTDOWN.cancelled() => Err(acp::AcpError::shutdown().into()),
            _ = slot.stop.cancelled() => Err(acp::AcpError::fatal("ACP conversation was closed").into()),
            reply = response => reply
                .map_err(|_| if acp::SHUTDOWN.is_cancelled() {
                    acp::AcpError::shutdown().into()
                } else {
                    acp::AcpError::transient("ACP agent disconnected before answering").into()
                })
                .and_then(|reply| reply),
        };
        let response = match reply.and_then(check_reply) {
            Ok(response) => response,
            Err(error) => {
                native.finish().await;
                // The owner controls backoff, retries and the updated tool
                // history. Do not turn its next attempt into an unrelated
                // fatal "conversation ended" error.
                if matches!(
                    classify_ai_error(&error),
                    AiErrorClass::RateLimit { .. }
                        | AiErrorClass::Transient { .. }
                        | AiErrorClass::RetrySession
                ) {
                    let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
                    if slots
                        .get(&id)
                        .is_some_and(|current| Arc::ptr_eq(current, &slot))
                    {
                        slots.remove(&id);
                    }
                }
                return Err(error);
            }
        };
        *state = State::Pending {
            native,
            request: digest(&request)?,
            messages: request.messages.len() + 1,
        };
        // The stage's close hook now owns cancellation until the next turn.
        cancel.0 = None;
        Ok(response)
    }

    pub async fn checkpoint(&self, checkpoint: Checkpoint) -> Result<()> {
        let slot = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&checkpoint.id)
            .cloned();
        // A tool-free initial answer may come from the response cache.
        // No native history exists to acknowledge until an actual turn runs.
        let Some(slot) = slot else { return Ok(()) };
        let mut state = slot.state.lock().await;
        match std::mem::replace(&mut *state, State::Failed) {
            State::Pending {
                native,
                request,
                messages,
            } if request == checkpoint.request && checkpoint.messages >= messages => {
                *state = State::Ready { native, checkpoint };
                Ok(())
            }
            _ => {
                slot.stop.cancel();
                anyhow::bail!("ACP checkpoint does not acknowledge the completed request")
            }
        }
    }

    pub fn close(&self, id: Uuid) {
        if let Some(slot) = self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
            slot.stop.cancel();
        }
    }
}

fn start(
    config: Config,
    request: AiRequest,
    stop: &CancellationToken,
    key: Key,
) -> (Native, oneshot::Receiver<Result<acp::AcpPrompt>>) {
    let (first, response) = oneshot::channel();
    let (channel, continuation) = acp::Continuation::new(first);
    let pending = continuation.reply();
    let stop = stop.clone();
    let endpoint = key.endpoint.clone();
    let actor = async move {
        let generate = config.run(request, Some(continuation));
        let generate = async {
            match endpoint {
                Some(endpoint) => ENDPOINT.scope(endpoint, generate).await,
                None => generate.await,
            }
        };
        tokio::select! {
            biased;
            _ = acp::SHUTDOWN.cancelled() => {
                let _ = pending.complete(Err(acp::AcpError::shutdown().into()));
            },
            _ = stop.cancelled() => {
                let _ = pending.complete(Err(acp::AcpError::fatal("ACP conversation was closed").into()));
            },
            result = generate => if let Err(error) = result {
                let _ = pending.complete(Err(error));
            },
        }
    };
    let task = acp::TASKS.spawn(actor.in_current_span().with_current_subscriber());
    (Native { key, channel, task }, response)
}

#[cfg(test)]
mod tests;
