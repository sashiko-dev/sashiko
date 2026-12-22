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

use super::{AcpError, AcpPrompt};
use anyhow::{Result, ensure};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

pub(crate) struct Followup {
    pub prompt: String,
    pub deadline: (tokio::time::Instant, AcpError),
    pub reply: oneshot::Sender<Result<AcpPrompt>>,
}

/// One response slot spans startup and all later prompt errors, so a caller
/// receives the original classified diagnostic even if initialization fails.
#[derive(Clone)]
pub(crate) struct Reply(Arc<Mutex<Option<oneshot::Sender<Result<AcpPrompt>>>>>);

impl Reply {
    pub fn complete(&self, result: Result<AcpPrompt>) -> Result<()> {
        if let Some(sender) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            sender
                .send(result)
                .map_err(|_| anyhow::anyhow!("ACP turn caller left"))?;
        }
        Ok(())
    }

    pub(super) fn replace(&self, sender: oneshot::Sender<Result<AcpPrompt>>) -> Result<()> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(slot.is_none(), "ACP turn is already active");
        *slot = Some(sender);
        Ok(())
    }
}

pub(crate) struct Continuation {
    pub(super) requests: mpsc::Receiver<Followup>,
    pub(super) reply: Reply,
}

impl Continuation {
    pub fn new(first: oneshot::Sender<Result<AcpPrompt>>) -> (mpsc::Sender<Followup>, Self) {
        let (tx, requests) = mpsc::channel(1);
        (
            tx,
            Self {
                requests,
                reply: Reply(Arc::new(Mutex::new(Some(first)))),
            },
        )
    }

    pub fn reply(&self) -> Reply {
        self.reply.clone()
    }
}
