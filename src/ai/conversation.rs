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

//! Checkpoint native turns after the stage owner records their tool results.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(any(feature = "server", test))]
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
#[cfg(any(feature = "server", test))]
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{AiMessage, AiProvider, AiRequest};

pub(crate) fn digest(value: &impl Serialize) -> Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(value)?).into())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    pub id: Uuid,
    pub request: [u8; 32],
    pub history: [u8; 32],
    pub messages: usize,
}

impl Checkpoint {
    pub fn new(request: &AiRequest, history: &[AiMessage]) -> Result<Self> {
        Ok(Self {
            id: request
                .conversation_id
                .ok_or_else(|| anyhow::anyhow!("missing conversation ID"))?,
            request: digest(request)?,
            history: digest(&history)?,
            messages: history.len(),
        })
    }

    pub(crate) fn suffix<'a>(&self, request: &'a AiRequest) -> Result<&'a [AiMessage]> {
        ensure!(
            request.conversation_id == Some(self.id),
            "ACP conversation mismatch"
        );
        let prefix = request
            .messages
            .get(..self.messages)
            .ok_or_else(|| anyhow::anyhow!("ACP history was shortened"))?;
        ensure!(
            digest(&prefix)? == self.history,
            "ACP acknowledged history changed"
        );
        ensure!(
            request.messages.len() > self.messages,
            "ACP continuation contains no new input"
        );
        Ok(&request.messages[self.messages..])
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Event {
    Checkpoint(Checkpoint),
    Close { id: Uuid },
}

/// Closing is synchronous so cancellation does not leave native agents idle.
pub(crate) struct Guard<'a> {
    provider: &'a dyn AiProvider,
    id: Uuid,
}

impl<'a> Guard<'a> {
    pub fn new(provider: &'a dyn AiProvider, id: Uuid) -> Self {
        Self { provider, id }
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.provider.close_conversation(self.id);
    }
}

pub(crate) async fn send(event: Event) -> Result<()> {
    let line = serde_json::json!({"type":"ai_conversation", "payload":event}).to_string();
    super::ipc_writer().write_line(&line).await
}

pub(crate) fn close_remote(id: Uuid) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            if let Err(error) = send(Event::Close { id }).await {
                tracing::warn!(%id, %error, "Failed to close remote conversation");
            }
        });
    }
}

/// The daemon ties native conversations to the worker that created them.
/// A worker crash cannot leave idle actors, or queued AI requests that can
/// start an actor after the worker's close event.
#[cfg(any(feature = "server", test))]
pub(crate) struct Owned {
    provider: Arc<dyn AiProvider>,
    stages: Mutex<HashMap<Uuid, CancellationToken>>,
}

#[cfg(any(feature = "server", test))]
impl Owned {
    pub fn new(provider: Arc<dyn AiProvider>) -> Self {
        Self {
            provider,
            stages: Default::default(),
        }
    }

    pub fn track(&self, id: Uuid) -> CancellationToken {
        self.stages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_default()
            .clone()
    }

    pub async fn apply(&self, event: Event) -> Result<()> {
        match event {
            Event::Checkpoint(checkpoint) => {
                ensure!(
                    self.stages
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&checkpoint.id)
                        .is_some_and(|stop| !stop.is_cancelled()),
                    "checkpoint belongs to another worker"
                );
                self.provider.checkpoint_conversation(checkpoint).await
            }
            Event::Close { id } => {
                if let Some(stop) = self
                    .stages
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                    .cloned()
                {
                    stop.cancel();
                    self.provider.close_conversation(id);
                }
                Ok(())
            }
        }
    }
}

#[cfg(any(feature = "server", test))]
impl Drop for Owned {
    fn drop(&mut self) {
        for (id, stop) in self
            .stages
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            stop.cancel();
            self.provider.close_conversation(id);
        }
    }
}

#[cfg(test)]
mod tests;
