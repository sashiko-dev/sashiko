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

//! Payload-free progress records for waits that precede a usage report.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

const TARGET: &str = "sashiko::ai::wait";
const INTERVAL: Duration = Duration::from_secs(15);

pub(super) struct Wait {
    pub id: u64,
    operation: &'static str,
    conversation: Option<Uuid>,
}

impl Wait {
    pub(super) fn new(operation: &'static str, conversation: Option<Uuid>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            operation,
            conversation,
        }
    }

    pub(super) fn run<T, E>(
        self,
        work: impl Future<Output = Result<T, E>>,
    ) -> impl Future<Output = Result<T, E>> {
        self.observe(work, Result::is_ok)
    }

    pub(super) fn delay<T>(self, work: impl Future<Output = T>) -> impl Future<Output = T> {
        self.observe(work, |_| true)
    }

    async fn observe<T>(
        self,
        work: impl Future<Output = T>,
        success: impl FnOnce(&T) -> bool,
    ) -> T {
        // Keep just one copy of potentially large protocol futures. Both
        // paths poll that same future in place, even across timer ticks.
        let mut work = std::pin::pin!(work);
        if !tracing::enabled!(target: TARGET, tracing::Level::DEBUG) {
            return work.await;
        }
        let mut active = Active {
            wait: self,
            started: Instant::now(),
            outcome: "dropped",
        };
        active.record("start");
        loop {
            tokio::select! {
                biased;
                result = &mut work => {
                    active.outcome = if success(&result) { "ok" } else { "error" };
                    return result;
                }
                _ = tokio::time::sleep(INTERVAL) => active.record("waiting"),
            }
        }
    }
}

struct Active {
    wait: Wait,
    started: Instant,
    outcome: &'static str,
}

impl Active {
    fn record(&self, state: &'static str) {
        tracing::debug!(target: TARGET, "ai_wait {}", json!({
            "wait_id": self.wait.id, "operation": self.wait.operation, "state": state,
            "conversation": self.wait.conversation,
            "elapsed_ms": self.started.elapsed().as_millis(),
        }));
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.record(self.outcome);
    }
}
