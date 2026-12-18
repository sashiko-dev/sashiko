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
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;

const TARGET: &str = "sashiko::ai::wait";
const INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PollTiming {
    pub polls: u64,
    pub wakes: u64,
    pub max_wake_to_poll_us: u64,
    pub max_poll_us: u64,
}

struct PollCounters {
    started: Instant,
    polls: AtomicU64,
    wakes: AtomicU64,
    pending_wake_us: AtomicU64,
    max_wake_to_poll_us: AtomicU64,
    max_poll_us: AtomicU64,
}

struct ForwardWake {
    counters: Arc<PollCounters>,
    downstream: Waker,
}

impl Wake for ForwardWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.counters.wakes.fetch_add(1, Ordering::Relaxed);
        let when = self.counters.started.elapsed().as_micros() as u64 + 1;
        let _ = self.counters.pending_wake_us.compare_exchange(
            0,
            when,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        self.downstream.wake_by_ref();
    }
}

/// Observe the existing future and its waker without adding any timer or I/O.
/// Call only when tracing is enabled; each poll wraps the caller's waker.
pub(super) async fn poll_timed<T>(work: impl Future<Output = T>) -> (T, PollTiming) {
    let counters = Arc::new(PollCounters {
        started: Instant::now(),
        polls: AtomicU64::new(0),
        wakes: AtomicU64::new(0),
        pending_wake_us: AtomicU64::new(0),
        max_wake_to_poll_us: AtomicU64::new(0),
        max_poll_us: AtomicU64::new(0),
    });
    let mut work = std::pin::pin!(work);
    let value = std::future::poll_fn(|cx| {
        counters.polls.fetch_add(1, Ordering::Relaxed);
        let first_wake = counters.pending_wake_us.swap(0, Ordering::Relaxed);
        if first_wake != 0 {
            let lag = counters
                .started
                .elapsed()
                .as_micros()
                .saturating_add(1)
                .saturating_sub(first_wake as u128) as u64;
            counters
                .max_wake_to_poll_us
                .fetch_max(lag, Ordering::Relaxed);
        }
        let waker = Waker::from(Arc::new(ForwardWake {
            counters: counters.clone(),
            downstream: cx.waker().clone(),
        }));
        let mut wrapped = Context::from_waker(&waker);
        let polled_at = Instant::now();
        let result = work.as_mut().poll(&mut wrapped);
        counters
            .max_poll_us
            .fetch_max(polled_at.elapsed().as_micros() as u64, Ordering::Relaxed);
        result
    })
    .await;
    let timing = PollTiming {
        polls: counters.polls.load(Ordering::Relaxed),
        wakes: counters.wakes.load(Ordering::Relaxed),
        max_wake_to_poll_us: counters.max_wake_to_poll_us.load(Ordering::Relaxed),
        max_poll_us: counters.max_poll_us.load(Ordering::Relaxed),
    };
    (value, timing)
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    #[tokio::test(flavor = "current_thread")]
    async fn poll_timing_detects_delayed_repoll() {
        let mut first = true;
        let ((), timing) = poll_timed(std::future::poll_fn(|cx| {
            if first {
                first = false;
                cx.waker().wake_by_ref();
                std::thread::sleep(Duration::from_millis(20));
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        }))
        .await;
        assert_eq!(timing.polls, 2);
        assert_eq!(timing.wakes, 1);
        assert!(timing.max_wake_to_poll_us >= 15_000);
        assert!(timing.max_poll_us >= 15_000);
    }
}
