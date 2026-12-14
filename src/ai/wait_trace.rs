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

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

const TARGET: &str = "sashiko::ai::wait";
const INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Default)]
struct Progress {
    last: Option<(&'static str, Instant)>,
    delta_count: u64,
    delta_bytes: u64,
}

tokio::task_local! {
    // Accessed synchronously by the operation being polled. A nested wait
    // has its own event clock and restores its caller's on return.
    static PROGRESS: Cell<Progress>;
}

pub(super) fn event(label: &'static str) {
    let _ = PROGRESS.try_with(|p| {
        p.set(Progress {
            last: Some((label, Instant::now())),
            ..p.get()
        })
    });
}

pub(super) fn deltas(delta_count: u64, delta_bytes: u64) {
    let _ = PROGRESS.try_with(|p| {
        p.set(Progress {
            delta_count,
            delta_bytes,
            ..p.get()
        })
    });
}

#[derive(Clone)]
pub(super) struct Wait {
    pub id: u64,
    operation: &'static str,
    conversation: Option<Uuid>,
    pub warm_group: Option<u64>,
    pub request_id: Option<u64>,
}

impl Wait {
    pub(super) fn new(operation: &'static str, conversation: Option<Uuid>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            operation,
            conversation,
            warm_group: None,
            request_id: None,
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
        PROGRESS
            .scope(Cell::default(), async move {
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
            })
            .await
    }
}

struct Active {
    wait: Wait,
    started: Instant,
    outcome: &'static str,
}

impl Active {
    fn record(&self, state: &'static str) {
        let progress = PROGRESS.try_with(Cell::get).unwrap_or_default();
        tracing::debug!(target: TARGET, "ai_wait {}", json!({
            "wait_id": self.wait.id, "operation": self.wait.operation, "state": state,
            "conversation": self.wait.conversation, "request_id": self.wait.request_id,
            "warm_group": self.wait.warm_group.map(|group| format!("{group:016x}")),
            "elapsed_ms": self.started.elapsed().as_millis(),
            "last_event": progress.last.map(|(label, _)| label),
            "event_age_ms": progress.last.map(|(_, at)| at.elapsed().as_millis()),
            "delta_count": progress.delta_count, "delta_bytes": progress.delta_bytes,
        }));
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.record(self.outcome);
    }
}
