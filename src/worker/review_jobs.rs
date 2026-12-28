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

//! Process shutdown for review jobs that outlive their spawning loop.

use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::warn;

static STOP: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::Sender::new(false));
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

// Shutdown is permanent. Scope both subscription and shutdown to the test
// driving the command so other tests can continue to start jobs.
#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_STOP: watch::Sender<bool>;
}

fn stop_sender() -> watch::Sender<bool> {
    #[cfg(test)]
    if let Ok(stop) = TEST_STOP.try_with(Clone::clone) {
        return stop;
    }
    STOP.clone()
}

/// Keep the subscription through any asynchronous cleanup after cancellation.
pub(crate) struct Shutdown(watch::Receiver<bool>);

impl Shutdown {
    pub(crate) fn subscribe() -> Self {
        Self(stop_sender().subscribe())
    }

    pub(crate) async fn cancelled(&mut self) {
        let _ = self.0.wait_for(|stopping| *stopping).await;
    }
}

/// Subscribe before spawning, including for children of a supervisor
/// that has since restarted. Cancellation is not a panic or a failed job.
pub(crate) fn track<F: Future>(job: F) -> impl Future<Output = Option<F::Output>> {
    run(Shutdown::subscribe(), job)
}

pub(crate) fn spawn<F>(job: F) -> tokio::task::JoinHandle<Option<F::Output>>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(track(job))
}

async fn run<F: Future>(mut stop: Shutdown, job: F) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => None,
        result = job => Some(result),
    }
}

/// Drop jobs and their claims before a provider can report shutdown as
/// a review failure. The database recovers unfinished work on restart.
pub async fn shutdown() {
    if !drain(&stop_sender(), SHUTDOWN_GRACE).await {
        warn!("Timed out waiting for detached review jobs to stop");
    }
}

async fn drain(stop: &watch::Sender<bool>, grace: Duration) -> bool {
    stop.send_replace(true);
    timeout(grace, stop.closed()).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_drops_detached_jobs_and_rejects_late_work() {
        let stop = watch::Sender::new(false);
        let (started, ready) = tokio::sync::oneshot::channel();
        let guard = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let held = guard.clone().acquire_owned().await.unwrap();
        tokio::spawn(run(Shutdown(stop.subscribe()), async move {
            let _held = held;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        }));
        ready.await.unwrap();
        assert!(drain(&stop, Duration::from_secs(1)).await);
        assert_eq!(guard.available_permits(), 1);
        assert!(
            run(Shutdown(stop.subscribe()), async { panic!("late job") })
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn shutdown_waits_for_cleanup_after_cancellation() {
        let stop = watch::Sender::new(false);
        let mut shutdown = Shutdown(stop.subscribe());
        let mut draining = Box::pin(drain(&stop, Duration::from_secs(1)));
        assert!(futures_util::poll!(&mut draining).is_pending());
        shutdown.cancelled().await;
        assert!(futures_util::poll!(&mut draining).is_pending());
        drop(shutdown);
        assert!(draining.await);
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_indefinitely_for_a_stuck_job() {
        let stop = watch::Sender::new(false);
        let held = stop.subscribe();
        assert!(!drain(&stop, Duration::from_millis(10)).await);
        assert!(*held.borrow());
        drop(held);
        assert!(drain(&stop, Duration::from_secs(1)).await);
    }
}
