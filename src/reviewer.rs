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

use crate::ReviewStatus;
use crate::ai::quota::QuotaManager;
use crate::ai::{
    AiProvider, AiRequest, AiResponse, AiUsage, RemoteAiErrorPayload, classify_ai_error,
    create_provider_cached,
};
use crate::baseline::{BaselineRegistry, BaselineResolution, CommitId, extract_files_from_diff};
use crate::db::{
    AiInteractionParams, Database, EmbargoReleaseMode, EmbargoReleaseToken, Finding, PatchsetRow,
    Severity,
};
use crate::email_policy::EmailPolicyConfig;
use crate::email_router::{Action as EmailAction, EmailRouter};
use crate::git_ops::{GitWorktree, PatchApplyFailure, get_commit_hash};
use crate::prerequisites::{PrerequisitePatch, resolve_prerequisites_from_lore};
use crate::settings::Settings;
use crate::utils::redact_secret;
use crate::worker::prompts::ReviewError;
use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};
use tracing::{debug, error, info, warn};

#[derive(Clone, Debug, Default)]
pub struct WorkerSubprocessOverrides {
    pub prompts: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub report_preexisting: bool,
    /// Drop file-sourced `[[review.docs]]` inside the worker because the
    /// parent resolved a repo-local settings file (e.g. `sashiko benchmark`
    /// inside a checkout); env vars and CLI `--docs` flags are preserved.
    pub ignore_file_docs: bool,
    /// Set exclusively by the daemon `Reviewer` when its config file lives
    /// outside `git.repository_path`, allowing workers to keep the daemon's
    /// working-directory `Settings.toml` `[[review.docs]]` while still
    /// rejecting any settings file located inside `--repo`.
    pub trust_daemon_file_docs: bool,
    pub skip_patch_ids: std::collections::HashSet<i64>,
    /// Set per patchset by the related pre-existing bug gate, never daemon-wide.
    pub related_preexisting: crate::related_preexisting::RelatedPreexistingMode,
}

#[derive(Debug)]
struct WorkerShuttingDown;

impl std::fmt::Display for WorkerShuttingDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reviewer is shutting down")
    }
}

impl std::error::Error for WorkerShuttingDown {}

#[derive(Clone)]
struct ActiveWorkerTracker(Arc<tokio::sync::watch::Sender<usize>>);

impl Default for ActiveWorkerTracker {
    fn default() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(0);
        Self(Arc::new(tx))
    }
}

impl ActiveWorkerTracker {
    fn enter(&self) -> ActiveWorkerGuard {
        self.0.send_modify(|n| *n += 1);
        ActiveWorkerGuard(Arc::clone(&self.0))
    }

    async fn wait_idle(&self, limit: std::time::Duration) {
        let mut rx = self.0.subscribe();
        let _ = tokio::time::timeout(limit, rx.wait_for(|&n| n == 0)).await;
    }
}

struct ActiveWorkerGuard(Arc<tokio::sync::watch::Sender<usize>>);

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

#[derive(Clone, Default)]
struct WorkerShutdown {
    stopping: CancellationToken,
    worker_stopping: CancellationToken,
    active_workers: ActiveWorkerTracker,
}

#[derive(Clone)]
struct ReviewContext {
    review_tasks: TaskTracker,
    semaphore: Arc<Semaphore>,
    llm_semaphore: Arc<Semaphore>,
    db: Arc<Database>,
    settings: Settings,
    baseline_registry: Arc<BaselineRegistry>,
    quota_manager: Arc<QuotaManager>,
    target_review_count: usize,
    provider: Arc<dyn AiProvider>,
    worker_overrides: WorkerSubprocessOverrides,
    shutdown: WorkerShutdown,
}

enum PatchResult {
    Success,
    ReviewFailed,
    Cancelled,
}

#[derive(Default)]
struct ReviewUsage {
    by_model: HashMap<String, AiUsage>,
    total: AiUsage,
    uncached: usize,
    output: usize,
    charged: bool,
}

impl ReviewUsage {
    fn charge(
        &mut self,
        models: impl IntoIterator<Item = (String, AiUsage)>,
        usage: Option<&AiUsage>,
        limits: &crate::settings::ReviewSettings,
    ) -> Result<(), ReviewError> {
        for (model, count) in models {
            self.by_model.entry(model).or_default().accumulate(&count);
        }
        if let Some(usage) = usage {
            self.charged = true;
            self.total.accumulate(usage);
            self.uncached = self.uncached.saturating_add(usage.uncached_tokens());
            self.output = self.output.saturating_add(usage.completion_tokens);
        }
        if limits.max_total_tokens > 0 && self.uncached > limits.max_total_tokens {
            return Err(ReviewError::BudgetExceeded(format!(
                "Token budget exceeded: {} uncached input + output tokens used > {} limit",
                self.uncached, limits.max_total_tokens
            )));
        }
        if limits.max_total_output_tokens > 0 && self.output > limits.max_total_output_tokens {
            return Err(ReviewError::BudgetExceeded(format!(
                "Output token budget exceeded: {} output tokens used > {} limit",
                self.output, limits.max_total_output_tokens
            )));
        }
        Ok(())
    }
}

fn can_retry_worker_result(output: &Value, retries: u32, max_retries: u32) -> bool {
    retries < max_retries && output["terminal_non_completion"] != true
}

fn review_model_label(output: &Value, configured_model: &str) -> String {
    let Some(models) = output["model_usage"].as_object() else {
        return configured_model.to_string();
    };
    let mut names = models
        .keys()
        .filter(|name| *name != crate::ai::UNATTRIBUTED_USAGE)
        .cloned()
        .collect::<Vec<_>>();
    names.sort();
    match names.len() {
        0 => configured_model.to_string(),
        1 => names.remove(0),
        _ => format!("mixed:{}", names.join("+")),
    }
}

/// A patch waiting in a patchset's review queue.
struct ValidJob {
    patch_id: i64,
    index: i64,
    commit_sha: Option<String>,
    diff: String,
}

/// Upper bound on a stored patchset failure reason, in bytes. The reason
/// is shown in the web UI; the daemon log keeps the full errors.
const MAX_FAILED_REASON_LEN: usize = 2000;

/// Caps `reason` at [`MAX_FAILED_REASON_LEN`] on a character boundary.
fn truncate_failed_reason(reason: &str) -> String {
    if reason.len() <= MAX_FAILED_REASON_LEN {
        return reason.to_string();
    }
    const ELLIPSIS: &str = "...";
    let mut end = MAX_FAILED_REASON_LEN - ELLIPSIS.len();
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ELLIPSIS}", &reason[..end])
}

/// The patchset failure reason for the patches that did not get a review,
/// out of the `total` patches queued.
fn summarize_patch_failures(failures: &[String], total: usize) -> String {
    let total = total.max(failures.len());
    truncate_failed_reason(&format!(
        "{} of {} patch reviews failed: {}",
        failures.len(),
        total,
        failures.join("; ")
    ))
}

#[derive(Serialize)]
struct BaselineAttempt {
    baseline: String,
    status: String,
    log: String,
}

static INTERACTION_ID_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Budget for one fetch of a missing base-commit, and for the search of
/// the trees that may hold it.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn generate_interaction_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let epoch_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    generate_interaction_id_at(epoch_millis)
}

fn generate_interaction_id_at(epoch_millis: u128) -> String {
    let sequence = INTERACTION_ID_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("rev_{}_{}", epoch_millis, sequence)
}

fn git_am_message(author: &str, date: i64, subject: &str, diff: &str) -> Result<String> {
    let date = chrono::DateTime::from_timestamp(date, 0)
        .ok_or_else(|| anyhow!("timestamp {date} is outside chrono's supported range"))?
        .with_timezone(&chrono::Local)
        .to_rfc2822();
    Ok(format!(
        "From: {author}\nDate: {date}\nSubject: {subject}\n\n{diff}\n"
    ))
}

/// The `Reviewer` service orchestrates the review process for patchsets.
///
/// It manages:
/// - Baseline resolution and worktree preparation.
/// - AI-based code review execution.
/// - Patch application verification.
/// - Interaction with the database and external tools.
pub struct Reviewer {
    db: Arc<Database>,
    settings: Settings,
    semaphore: Arc<Semaphore>,
    llm_semaphore: Arc<Semaphore>,
    baseline_registry: Arc<BaselineRegistry>,
    quota_manager: Arc<QuotaManager>,
    provider: Arc<dyn AiProvider>,
    worker_overrides: WorkerSubprocessOverrides,
    initialized: std::sync::atomic::AtomicBool,
    review_tasks: TaskTracker,
    stopping: CancellationToken,
    worker_stopping: CancellationToken,
    active_workers: ActiveWorkerTracker,
}

impl Reviewer {
    /// Creates a new `Reviewer` instance.
    ///
    /// # Arguments
    ///
    /// * `db` - The database connection.
    /// * `settings` - Application settings.
    pub async fn new(db: Arc<Database>, settings: Settings) -> Self {
        let concurrency = settings.review.concurrency;
        let repo_path = PathBuf::from(&settings.git.repository_path);

        let baseline_registry = match BaselineRegistry::new(
            &repo_path,
            settings.git.custom_remotes.clone(),
            settings.project.kind,
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                error!(
                    "Failed to initialize BaselineRegistry: {}. Using empty registry.",
                    e
                );
                Arc::new(
                    BaselineRegistry::new(
                        &repo_path,
                        settings.git.custom_remotes.clone(),
                        settings.project.kind,
                    )
                    .unwrap_or_else(|_| {
                        panic!("Critical error initializing BaselineRegistry: {}", e)
                    }),
                )
            }
        };

        let provider = create_provider_cached(&settings.ai, Some(settings.database.url.as_str()))
            .await
            .expect("Failed to create AI provider");

        let llm_concurrency = crate::ai::concurrency_limited_provider::llm_permits(concurrency);
        let quota_manager = Arc::new(QuotaManager::with_limits(
            settings.ai.max_rps,
            settings.ai.max_tpm,
        ));

        Self {
            db,
            settings,
            semaphore: Arc::new(Semaphore::new(concurrency)),
            llm_semaphore: Arc::new(Semaphore::new(llm_concurrency)),
            baseline_registry,
            quota_manager,
            provider,
            worker_overrides: WorkerSubprocessOverrides::default(),
            initialized: std::sync::atomic::AtomicBool::new(false),
            review_tasks: TaskTracker::new(),
            stopping: CancellationToken::new(),
            worker_stopping: CancellationToken::new(),
            active_workers: ActiveWorkerTracker::default(),
        }
    }

    pub fn with_worker_overrides(mut self, overrides: WorkerSubprocessOverrides) -> Self {
        self.worker_overrides = overrides;
        self
    }

    /// Starts the reviewer service loop.
    ///
    /// This method runs indefinitely, polling the database for pending patchsets
    /// and processing them. It handles concurrency limits and worktree cleanup.
    pub async fn start(&self) {
        info!(
            "Starting Reviewer service with concurrency limit: {}",
            self.settings.review.concurrency
        );

        if self.settings.ai.no_ai {
            info!(
                "AI interactions disabled via settings. Reviewer service will skip AI analysis but verify patch application."
            );
        }

        // Only wipe previous worktrees and reset in-flight review statuses on
        // the initial daemon startup. If `Reviewer::start` is restarted by the
        // worker supervisor after a panic, detached review tasks spawned before
        // the panic may still be using their worktrees under `worktree_dir`.
        if !self
            .initialized
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // The daemon is required to name a worktree directory, so this
            // only unwraps what validate_for_daemon checked.
            if let Some(worktree_dir) = self.settings.review.worktree_dir.clone().map(PathBuf::from)
                && let Err(e) = tokio::task::spawn_blocking(move || {
                    if worktree_dir.exists() {
                        debug!(
                            "Cleaning up previous worktree directory: {:?}",
                            worktree_dir
                        );
                        if let Err(e) = std::fs::remove_dir_all(&worktree_dir) {
                            error!("Failed to cleanup worktree directory: {}", e);
                        }
                    }
                    if let Err(e) = std::fs::create_dir_all(&worktree_dir) {
                        error!("Failed to create worktree directory: {}", e);
                    }
                })
                .await
            {
                error!("Worktree directory initialization task failed: {}", e);
            }

            match self.db.reset_reviewing_status().await {
                Ok(count) => {
                    if count > 0 {
                        info!("Recovered {} interrupted reviews (reset to Pending)", count);
                    }
                }
                Err(e) => error!("Failed to reset reviewing status: {}", e),
            }
        }

        loop {
            let had_work = match self.process_pending_patchsets().await {
                Ok(count) => count > 0,
                Err(e) => {
                    error!("Error in reviewer loop: {}", e);
                    false
                }
            };

            if let Err(e) = self.release_embargoed_results().await {
                error!("Error releasing embargoed results: {}", e);
            }

            if !had_work {
                tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;
            }
        }
    }

    async fn process_pending_patchsets(&self) -> Result<usize> {
        let batch_size = self.settings.review.concurrency.max(10);
        let patchsets = self.db.get_pending_patchsets(batch_size).await?;

        if patchsets.is_empty() {
            return Ok(0);
        }

        let count = patchsets.len();
        debug!("Found {} pending patchsets for review", count);
        let mut claimed_count = 0usize;

        for mut patchset in patchsets {
            let permit = self.semaphore.clone().acquire_owned().await?;
            let target_review_count = patchset.target_review_count.unwrap_or(1) as usize;

            // Atomically claim only if still Pending (avoids reopening a patchset
            // that was cancelled while waiting for a semaphore permit) and bind a
            // monotonic claim generation so any superseded worker is fenced out.
            let generation = match self
                .db
                .claim_patchset_for_review_with_gen(patchset.id)
                .await
            {
                Ok(Some(generation)) => {
                    claimed_count += 1;
                    generation
                }
                Ok(None) => {
                    debug!(
                        "Skipping patchset {} as it is no longer Pending (likely cancelled)",
                        patchset.id
                    );
                    continue;
                }
                Err(e) => {
                    error!(
                        "Failed to update status to In Review for {}: {}",
                        patchset.id, e
                    );
                    continue;
                }
            };
            patchset.status = Some(ReviewStatus::InReview.as_str().to_string());
            let claimed_db = Arc::new(self.db.with_patchset_claim(patchset.id, generation));
            match claimed_db.get_patchset_embargo_until(patchset.id).await {
                Ok(fresh) => patchset.embargo_until = fresh,
                Err(e) => {
                    error!(
                        "Failed to refresh embargo_until for claimed patchset {}; failing review to avoid leaking an embargo: {}",
                        patchset.id, e
                    );
                    Self::mark_patchset_failed_unless_cancelled(
                        &claimed_db,
                        patchset.id,
                        &format!("Failed to read embargo_until after claim: {e:#}"),
                    )
                    .await;
                    let _ = claimed_db.release_patchset_claim().await;
                    continue;
                }
            }

            // Each claimed series shares one fresh Codex catalog across its
            // stages. Keep the daemon's cache connection and statistics.
            let provider = if self.settings.ai.provider.eq_ignore_ascii_case("codex-cli") {
                let codex = crate::ai::codex_cli::CodexCliProvider::new(
                    self.settings.ai.model.clone(),
                    self.settings.ai.codex_cli.as_ref(),
                );
                crate::ai::decorate_uncached(self.provider.clone(), move |_| Arc::new(codex))
            } else {
                self.provider.clone()
            };

            let context = ReviewContext {
                review_tasks: self.review_tasks.clone(),
                semaphore: self.semaphore.clone(),
                llm_semaphore: self.llm_semaphore.clone(),
                db: claimed_db.clone(),
                settings: self.settings.clone(),
                baseline_registry: self.baseline_registry.clone(),
                quota_manager: self.quota_manager.clone(),
                target_review_count,
                provider,
                worker_overrides: self.worker_overrides.clone(),
                shutdown: WorkerShutdown {
                    stopping: self.stopping.clone(),
                    worker_stopping: self.worker_stopping.clone(),
                    active_workers: self.active_workers.clone(),
                },
            };

            let patchset_id = patchset.id;
            Self::spawn_supervised_patchset_review(
                &self.review_tasks,
                self.stopping.clone(),
                claimed_db,
                permit,
                patchset_id,
                Self::review_patchset_task(context, patchset),
            );
        }

        Ok(claimed_count)
    }

    /// Run a foreground benchmark with a dispatcher that also stops when
    /// the caller drops the progress future on interrupt.
    pub(crate) async fn run_until(self, progress: impl Future<Output = Result<()>>) -> Result<()> {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        // Subscribe before spawning and hold the subscription through
        // shutdown so process cleanup waits for the patch workers too.
        let mut shutdown = crate::worker::review_jobs::Shutdown::subscribe();
        let mut task = tokio::spawn(async move {
            let dispatcher = std::panic::AssertUnwindSafe(self.start());
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => Ok(()),
                _ = stopped => Ok(()),
                result = futures_util::FutureExt::catch_unwind(dispatcher) => result,
            };
            self.shutdown().await;
            if let Err(payload) = result {
                std::panic::resume_unwind(payload);
            }
        });
        let result = tokio::select! {
            result = progress => result,
            stopped = &mut task => {
                stopped?;
                anyhow::bail!("Reviewer stopped before completing reviews");
            }
        };
        drop(stop);
        task.await?;
        result
    }

    /// Stop the dispatcher before calling this, then drain its active reviews
    /// before shutting down providers. Interrupted rows remain resumable.
    pub async fn shutdown(&self) {
        // Signal in-flight worker subprocesses first and wait for them to run
        // SIGTERM -> SIGKILL cleanup before cancelling outer review tasks so
        // cmd.kill_on_drop(true) does not bypass worker signal handlers.
        // Kept strictly below review_jobs::SHUTDOWN_GRACE (3s) so callers such
        // as Reviewer::run_until() finish draining before shutdown_cli() exits.
        // Returns immediately when no worker subprocess is active.
        self.worker_stopping.cancel();
        self.active_workers.wait_idle(WORKER_SHUTDOWN_DRAIN).await;
        self.stopping.cancel();
        self.review_tasks.close();
        self.review_tasks.wait().await;
    }

    /// Fails the patchset and its unfinished review rows with `reason`,
    /// unless the run was cancelled or superseded meanwhile.
    async fn mark_patchset_failed_unless_cancelled(db: &Database, patchset_id: i64, reason: &str) {
        let reason = truncate_failed_reason(reason);
        if let Err(e) =
            Self::fail_orphaned_in_review_rows_with_retry(db, patchset_id, &reason).await
        {
            warn!(
                "Failed to fail orphaned In Review rows for patchset {}: {}",
                patchset_id, e
            );
        }
        match Self::complete_patchset_review_status_with_retry(
            db,
            patchset_id,
            ReviewStatus::Failed.as_str(),
            Some(&reason),
        )
        .await
        {
            Ok(_) => {
                let _ = db.release_patchset_claim().await;
            }
            Err(db_err) => {
                error!(
                    "Failed to mark patchset {} as Failed: {}",
                    patchset_id, db_err
                );
            }
        }
    }

    fn spawn_supervised_patchset_review<F>(
        tasks: &TaskTracker,
        stopping: CancellationToken,
        db: Arc<Database>,
        permit: tokio::sync::OwnedSemaphorePermit,
        patchset_id: i64,
        review_fut: F,
    ) -> tokio::task::JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        tasks.spawn(async move {
            let _permit = permit;
            let result = tokio::select! {
                biased;
                _ = stopping.cancelled() => return,
                result = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(review_fut)) => result,
            };
            if let Err(payload) = result {
                let reason = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "non-string panic payload".to_string());
                error!(
                    "Review task for patchset {} panicked ({}); marking as Failed",
                    patchset_id, reason
                );
                Self::mark_patchset_failed_unless_cancelled(
                    &db,
                    patchset_id,
                    &format!("Review task panicked: {reason}"),
                )
                .await;
            }
        })
    }

    async fn release_embargoed_results(&self) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let patchsets = self.db.get_releasable_embargoed_patchsets(now, 10).await?;

        if patchsets.is_empty() {
            return Ok(());
        }

        debug!(
            "Found {} embargoed patchsets eligible for release",
            patchsets.len()
        );

        for patchset in patchsets {
            let patchset_id = patchset.id;
            debug!("Releasing embargo for patchset {}", patchset_id);

            let context = ReviewContext {
                review_tasks: self.review_tasks.clone(),
                semaphore: self.semaphore.clone(),
                llm_semaphore: self.llm_semaphore.clone(),
                db: self.db.clone(),
                settings: self.settings.clone(),
                baseline_registry: self.baseline_registry.clone(),
                quota_manager: self.quota_manager.clone(),
                target_review_count: 1,
                provider: self.provider.clone(),
                worker_overrides: self.worker_overrides.clone(),
                shutdown: WorkerShutdown {
                    stopping: self.stopping.clone(),
                    worker_stopping: self.worker_stopping.clone(),
                    active_workers: self.active_workers.clone(),
                },
            };

            if let Err(e) = Self::release_patchset_results(&context, &patchset).await {
                error!("Failed to release patchset {}: {}", patchset_id, e);
            }
        }

        Ok(())
    }

    async fn resolve_effective_embargo_until(
        db: &Database,
        patchset_id: i64,
        cached: Option<i64>,
    ) -> Result<Option<i64>> {
        if cached.is_some() {
            return Ok(cached);
        }
        db.get_patchset_embargo_until(patchset_id).await
    }

    async fn clear_suppressed_embargo(db: &Database, patchset_id: i64) -> Result<()> {
        db.cancel_outbox_for_patchset(patchset_id, "Cancelled: superseded by newer series version")
            .await?;
        db.clear_patchset_embargo(patchset_id).await?;
        info!(
            "Cleared embargo for suppressed patchset {} without queueing notifications",
            patchset_id
        );
        Ok(())
    }

    async fn clear_suppressed_embargo_with_token(
        db: &Database,
        patchset_id: i64,
        token: EmbargoReleaseToken,
    ) -> Result<()> {
        if db
            .clear_suppressed_embargo_for_claim(patchset_id, token)
            .await?
        {
            info!(
                "Cleared embargo for suppressed patchset {} without queueing notifications",
                patchset_id
            );
        } else {
            debug!(
                "Skipped clearing suppressed embargo for patchset {}: release claim was lost or no longer suppressed",
                patchset_id
            );
        }
        Ok(())
    }

    async fn check_release_continuation(
        db: &Database,
        patchset_id: i64,
        token: Option<EmbargoReleaseToken>,
    ) -> Result<bool> {
        if let Some(tok) = token {
            match db.check_embargo_release_token(patchset_id, tok).await? {
                Some(EmbargoReleaseMode::Release) => Ok(true),
                Some(EmbargoReleaseMode::Suppressed) => {
                    Self::clear_suppressed_embargo_with_token(db, patchset_id, tok).await?;
                    Ok(false)
                }
                None => {
                    debug!(
                        "Aborting embargo release for patchset {}: release claim was lost",
                        patchset_id
                    );
                    Ok(false)
                }
            }
        } else if db.is_patchset_notifications_suppressed(patchset_id).await? {
            Self::clear_suppressed_embargo(db, patchset_id).await?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    async fn release_patchset_results(ctx: &ReviewContext, patchset: &PatchsetRow) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let Some((mode, token)) = ctx
            .db
            .claim_patchset_embargo_release_with_token(patchset.id, now)
            .await?
        else {
            debug!(
                "Patchset {} is no longer eligible for embargo release or is already claimed",
                patchset.id
            );
            return Ok(());
        };
        let result = match mode {
            EmbargoReleaseMode::Suppressed => {
                Self::clear_suppressed_embargo_with_token(&ctx.db, patchset.id, token).await
            }
            EmbargoReleaseMode::Release => {
                Self::queue_patchset_notifications_with_token(ctx, patchset, Some(token)).await
            }
        };
        if result.is_err()
            && let Err(e) = ctx
                .db
                .clear_patchset_embargo_release_claim_for(patchset.id, token)
                .await
        {
            error!(
                "Failed to clear embargo release claim for patchset {}: {}",
                patchset.id, e
            );
        }
        result
    }

    fn latest_completed_reviews_by_part(
        reviews: Vec<crate::db::ReleaseReview>,
    ) -> Vec<crate::db::ReleaseReview> {
        let mut by_part: std::collections::BTreeMap<(i64, i64), crate::db::ReleaseReview> =
            std::collections::BTreeMap::new();
        for review in reviews {
            let key = (review.index, review.patch_id);
            match by_part.get(&key) {
                Some(existing) if existing.id >= review.id => {}
                _ => {
                    by_part.insert(key, review);
                }
            }
        }
        by_part.into_values().collect()
    }

    /// The coverage a worker started with these settings gives a review of
    /// `diff`; run_review_tool_with_cmd_and_overrides passes the same settings
    /// as --cheap, --stages, --project, and SASHIKO_CONFIG / SASHIKO__REVIEW__TLA__*.
    async fn review_coverage(settings: &Settings, diff: &str) -> crate::db::ReviewCoverage {
        let review = &settings.review;
        let is_linux =
            settings.project.kind.unwrap_or_default() == crate::project::ProjectId::Linux;
        let (manual_has_tla, manual_has_combined) = match review.stages.as_deref() {
            Some(stages) => {
                let has_tla = stages.iter().any(|s| {
                    crate::workflows::guard::normalize_stage_name(s)
                        == crate::workflows::linux_patch_review::TLA_STAGE_NAME
                });
                let has_combined = stages.iter().any(|s| {
                    crate::workflows::guard::normalize_stage_name(s)
                        == crate::workflows::linux_patch_review::COMBINED_ANALYSIS_STAGE_NAME
                });
                (has_tla, has_combined)
            }
            None => (false, false),
        };
        let stage_includes_tla = review.stages.is_none() || manual_has_tla;
        let tla = is_linux
            && !review.cheap
            && !manual_has_combined
            && stage_includes_tla
            && (manual_has_tla
                || crate::workflows::linux_patch_review::diff_is_tla_eligible(
                    diff,
                    review.tla.max_exec_lines,
                ))
            && crate::local_review::tla_jar_is_available(&review.tla).await;
        crate::db::ReviewCoverage::new(review.cheap, review.stages.as_deref()).with_tla(tla)
    }

    /// How many clean reviews sharing a Git patch ID are compared byte for
    /// byte before giving up. A patch carried across many series has many
    /// copies, and the newest few are the ones a verdict should come from.
    const CLEAN_REVIEW_CANDIDATES: usize = 8;

    /// Picks the completed, finding-free review of an identical earlier copy
    /// of this patch, if `[review] skip_unchanged_clean` allows one.
    ///
    /// The Git patch ID only narrows the search; the diffs must match
    /// exactly, modulo rebase noise, because git patch-id ignores
    /// whitespace. The model and prompt check is on by default so a change
    /// to either re-reviews every patch, and the baseline check is off by
    /// default because a repost nearly always lands on a newer tip. The
    /// prior review must also have run at least the pipeline this one
    /// would: a verdict from a `review.cheap` pass or a `--stages` subset
    /// never stands in for a fuller review. And nobody may have replied to
    /// the copy that was reviewed.
    async fn find_inherited_clean_review(
        ctx: &ReviewContext,
        patchset_id: i64,
        index: i64,
        patch_id: i64,
        diff: &str,
        baseline_ref: &str,
        prompts_hash: Option<&str>,
    ) -> Result<Option<crate::db::CleanReviewCandidate>> {
        let Some(git_patch_id) = ctx.db.get_patch_git_patch_id(patch_id).await? else {
            return Ok(None);
        };
        let review = &ctx.settings.review;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let since = now.saturating_sub(
            i64::try_from(
                review
                    .skip_unchanged_clean_max_age_days
                    .saturating_mul(86_400),
            )
            .unwrap_or(i64::MAX),
        );
        let candidates = ctx
            .db
            .find_clean_review_candidates(
                &git_patch_id,
                patch_id,
                since,
                Self::CLEAN_REVIEW_CANDIDATES,
            )
            .await?;
        let wanted = Self::review_coverage(&ctx.settings, diff).await;
        for c in candidates {
            if !crate::prior_context::patch_diffs_equivalent(&c.diff, diff) {
                continue;
            }
            // Newest first: a later review of this same diff that found
            // something overrules every clean verdict before it.
            if c.has_findings {
                return Ok(None);
            }
            let same_model = c.model.as_deref() == Some(ctx.settings.ai.model.as_str())
                && c.prompts_hash.as_deref() == prompts_hash;
            // No setting waives the coverage check: any_model accepts
            // another model's verdict, not a narrower review's.
            if !c.coverage.covers(&wanted) || !(review.skip_unchanged_clean_any_model || same_model)
            {
                continue;
            }
            // The same tree means the same base commit and the same
            // patches applied ahead of this one. A rewritten 1/5 changes
            // what an untouched 3/5 is applied to.
            if review.skip_unchanged_clean_require_same_baseline
                && !(c.baseline_commit.as_deref() == Some(baseline_ref)
                    && Self::earlier_patches_unchanged(ctx, patchset_id, index, &c).await?)
            {
                continue;
            }
            // A reply to the reviewed copy is feedback the prior-feedback
            // audit exists to weigh. The audit finds it through lineage;
            // this copy was found by its diff and may have none, so the
            // gate in may_inherit_clean_verdict never saw the reply. The
            // same goes for a reply to any copy that already inherited
            // this verdict: v2 inherits from v1 and draws the criticism,
            // and v3 still lands on v1's review.
            let mut copies = vec![c.patch_message_id.clone()];
            copies.extend(ctx.db.get_inheriting_patch_message_ids(c.review_id).await?);
            for message_id in &copies {
                if ctx.db.patch_has_human_replies(message_id).await? {
                    return Ok(None);
                }
            }
            return Ok(Some(c));
        }
        Ok(None)
    }

    /// Whether the patches ahead of `index` in `patchset_id` match, one for
    /// one and in order, the patches ahead of the candidate in its series.
    async fn earlier_patches_unchanged(
        ctx: &ReviewContext,
        patchset_id: i64,
        index: i64,
        candidate: &crate::db::CleanReviewCandidate,
    ) -> Result<bool> {
        let ahead_of = |mut diffs: Vec<(i64, i64, String, String, String, i64, String)>,
                        part: i64| {
            diffs.retain(|d| d.1 < part);
            diffs.sort_by_key(|d| d.1);
            diffs
        };
        let ours = ahead_of(ctx.db.get_patch_diffs(patchset_id).await?, index);
        let theirs = ahead_of(
            ctx.db.get_patch_diffs(candidate.patchset_id).await?,
            candidate.part_index,
        );
        Ok(ours.len() == theirs.len()
            && ours
                .iter()
                .zip(&theirs)
                .all(|(a, b)| crate::prior_context::patch_diffs_equivalent(&a.2, &b.2)))
    }

    /// Whether this pass over `index` may reuse a clean verdict at all.
    ///
    /// A rerun raises the patchset's target review count to force a model
    /// run, so the count must still be one. And a patch whose prior-version
    /// context carries findings or human discussion needs the prior-feedback
    /// audit that only a full review performs; `PriorVersionContext::
    /// is_empty_for_audit` draws the same line.
    fn may_inherit_clean_verdict(ctx: &ReviewContext, input_payload: &Value, index: i64) -> bool {
        if !ctx.settings.review.skip_unchanged_clean || ctx.target_review_count > 1 {
            return false;
        }
        let needs_audit = input_payload
            .get("patches")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|p| p.get("index").and_then(Value::as_i64) == Some(index))
            .and_then(|p| p.get("prior_version_context"))
            .filter(|pvc| !pvc.is_null())
            .is_some_and(|pvc| {
                ["prior_findings", "discussion_threads"].iter().any(|key| {
                    pvc.get(key)
                        .and_then(Value::as_array)
                        .is_some_and(|items| !items.is_empty())
                })
            });
        !needs_audit
    }

    fn touches_only_ignored_files(diff: &str, ignore_files: &[String]) -> bool {
        let files = extract_files_from_diff(diff);
        !files.is_empty()
            && files
                .iter()
                .all(|f| ignore_files.iter().any(|ignored| f.starts_with(ignored)))
    }

    #[cfg(test)]
    async fn queue_patchset_notifications(
        ctx: &ReviewContext,
        patchset: &PatchsetRow,
    ) -> Result<()> {
        Self::queue_patchset_notifications_with_token(ctx, patchset, None).await
    }

    async fn queue_patchset_notifications_with_token(
        ctx: &ReviewContext,
        patchset: &PatchsetRow,
        token: Option<EmbargoReleaseToken>,
    ) -> Result<()> {
        if !Self::check_release_continuation(&ctx.db, patchset.id, token).await? {
            return Ok(());
        }
        let scoped_ctx;
        let release_ctx = if let Some(tok) = token {
            scoped_ctx = ReviewContext {
                db: Arc::new(ctx.db.with_embargo_release_token(patchset.id, tok)),
                ..ctx.clone()
            };
            &scoped_ctx
        } else {
            ctx
        };
        if patchset.status.as_deref() == Some("Reviewed") {
            let diffs = ctx.db.get_patch_diffs(patchset.id).await?;
            let is_multi_patch = diffs.len() > 1;
            let reviews = Self::latest_completed_reviews_by_part(
                ctx.db
                    .get_completed_reviews_for_release(patchset.id)
                    .await?,
            );

            for review in reviews {
                if !Self::check_release_continuation(&ctx.db, patchset.id, token).await? {
                    return Ok(());
                }
                if ctx
                    .db
                    .has_active_email_outbox_for_patch(review.patch_id)
                    .await?
                {
                    continue;
                }
                let ps_msg_id = patchset
                    .message_id
                    .as_deref()
                    .unwrap_or(&review.patch_message_id);
                Self::queue_notifications_for_patch(
                    release_ctx,
                    patchset.id,
                    Some(review.id),
                    review.patch_id,
                    &review.patch_message_id,
                    ps_msg_id,
                    review.index,
                    &review.inline_review,
                    Some(&review.findings),
                    &review.summary,
                    is_multi_patch,
                )
                .await?;
            }

            if !Self::check_release_continuation(&ctx.db, patchset.id, token).await? {
                return Ok(());
            }
            // A patch that inherited its verdict has no Reviewed row for
            // the loop above, and its Patchwork check was held back too.
            for (patch_msg_id, index) in ctx.db.get_inherited_clean_patches(patchset.id).await? {
                if !Self::check_release_continuation(&ctx.db, patchset.id, token).await? {
                    return Ok(());
                }
                let ps_msg_id = patchset.message_id.as_deref().unwrap_or(&patch_msg_id);
                Self::queue_inherited_patchwork_check(
                    release_ctx,
                    patchset.id,
                    &patch_msg_id,
                    ps_msg_id,
                    index,
                )
                .await?;
            }

            if is_multi_patch {
                if !Self::check_release_continuation(&ctx.db, patchset.id, token).await? {
                    return Ok(());
                }
                Self::queue_patchset_summary_email(release_ctx, patchset).await?;
            }
        }

        if !Self::check_release_continuation(&ctx.db, patchset.id, token).await? {
            return Ok(());
        }
        release_ctx
            .db
            .release_embargoed_forge_outbox(patchset.id)
            .await?;
        if let Some(tok) = token {
            if !ctx
                .db
                .clear_patchset_embargo_for_claim(patchset.id, tok)
                .await?
            {
                Self::clear_suppressed_embargo_with_token(&ctx.db, patchset.id, tok).await?;
                return Ok(());
            }
        } else {
            ctx.db.clear_patchset_embargo(patchset.id).await?;
        }
        info!("Embargo released successfully for patchset {}", patchset.id);
        Ok(())
    }

    pub(crate) async fn queue_forge_pr_comment(
        db: &Database,
        settings: &Settings,
        patchset: &PatchsetRow,
        diffs: &[(i64, i64, String, String, String, i64, String)],
    ) -> Result<()> {
        let Some(mr_url) = patchset.mr_url.as_deref() else {
            return Ok(());
        };
        let Some(pr_number) = patchset.mr_number else {
            return Ok(());
        };

        let registry = crate::forge::ForgeRegistry::builtins();
        let Some((provider, repo)) = registry.request_target(mr_url, pr_number) else {
            return Ok(());
        };

        let reviews = Self::latest_completed_reviews_by_part(
            db.get_completed_reviews_for_release(patchset.id).await?,
        );
        let patch_statuses = db.get_patch_statuses_for_patchset(patchset.id).await?;

        let total_parts = patchset.total_parts.unwrap_or(diffs.len() as u32) as usize;
        let mut series_summary: Option<String> = None;
        let mut items = Vec::new();

        for (patch_id, idx, _diff, subj, _auth, _date, msg_id) in diffs {
            let matching_review = reviews
                .iter()
                .find(|r| r.patch_id == *patch_id || r.index == *idx);
            if *idx == 0 {
                if let Some(r) = matching_review
                    && !r.summary.trim().is_empty()
                {
                    series_summary = Some(r.summary.clone());
                }
                continue;
            }
            let patch_status = patch_statuses
                .get(patch_id)
                .map(String::as_str)
                .unwrap_or("");
            let patch_failed = matches!(
                patch_status,
                "Failed" | "Failed To Apply" | "FailedToApply" | "error" | "Cancelled"
            );
            let failed = patch_failed
                || (matching_review.is_none() && !matches!(patch_status, "Skipped" | "Reviewed"));
            let is_sha = msg_id.len() == 40 && msg_id.chars().all(|c| c.is_ascii_hexdigit());
            let inline_review = if failed {
                None
            } else {
                matching_review
                    .map(|r| r.inline_review.clone())
                    .filter(|s| {
                        let t = s.trim();
                        !t.is_empty() && t != "No issues found."
                    })
            };
            items.push(crate::forge::PatchReviewSummaryItem {
                part_index: *idx as usize,
                total_parts,
                commit_id: if is_sha { Some(msg_id.clone()) } else { None },
                subject: subj.clone(),
                inline_review,
                failed,
            });
        }

        // A failed patchset must never be reported as clean, even when no
        // individual commit can be identified as the one that failed.
        let patchset_failed = db.get_patchset_status(patchset.id).await?.as_deref()
            == Some(ReviewStatus::Failed.as_str());

        let domain = if settings.project.domain.is_empty() {
            "sashiko.sashiko.dev"
        } else {
            settings.project.domain.as_str()
        };
        let slug = patchset
            .slug
            .as_deref()
            .or(patchset.message_id.as_deref())
            .unwrap_or("");
        let target_url = format!("https://{}/#/patchset/{}", domain, slug);

        let version =
            crate::forge::extract_mr_version_from_subject(patchset.subject.as_deref(), pr_number);
        let body = crate::forge::compose_pr_review_comment(
            version,
            items.len(),
            series_summary.as_deref(),
            &items,
            patchset_failed,
            &target_url,
        );

        let head_sha = items.last().and_then(|p| p.commit_id.as_deref());
        let now = chrono::Utc::now().timestamp();
        let is_embargoed = patchset.embargo_until.is_some_and(|t| t > now);
        let status = settings.forge.post_mode.outbox_status(is_embargoed);

        db.insert_forge_outbox(
            patchset.id,
            provider,
            &repo,
            pr_number,
            head_sha,
            &body,
            &target_url,
            status,
        )
        .await
    }

    async fn review_patchset_task(mut ctx: ReviewContext, mut patchset: PatchsetRow) {
        let patchset_id = patchset.id;
        if ctx.db.has_patchset_claim() {
            match Self::check_patchset_claim_active_with_retry(&ctx.db, patchset_id).await {
                Ok(true) => {
                    info!("Starting review for patchset {}", patchset_id);
                }
                Ok(false) => {
                    info!(
                        "Patchset {} was cancelled or superseded before review started, skipping",
                        patchset_id
                    );
                    let _ = ctx.db.release_patchset_claim().await;
                    return;
                }
                Err(e) => {
                    error!(
                        "Failed to verify active claim before starting review for patchset {}: {}",
                        patchset_id, e
                    );
                    Self::mark_patchset_failed_unless_cancelled(
                        &ctx.db,
                        patchset_id,
                        &format!("Failed to verify the review claim before starting: {e:#}"),
                    )
                    .await;
                    return;
                }
            }
        } else {
            if ctx
                .db
                .get_patchset_status(patchset_id)
                .await
                .ok()
                .flatten()
                .as_deref()
                == Some(ReviewStatus::Cancelled.as_str())
            {
                info!(
                    "Patchset {} was cancelled before review started, skipping",
                    patchset_id
                );
                return;
            }
            info!("Starting review for patchset {}", patchset_id);

            match ctx.db.enter_patchset_review_with_gen(patchset_id).await {
                Ok(Some(generation)) => {
                    ctx.db = Arc::new(ctx.db.with_patchset_claim(patchset_id, generation));
                }
                Ok(None) => {
                    info!(
                        "Patchset {} was cancelled before entering In Review, skipping",
                        patchset_id
                    );
                    return;
                }
                Err(e) => {
                    error!(
                        "Failed to update status to In Review for {}: {}",
                        patchset_id, e
                    );
                    return;
                }
            }
        }

        let diffs = match ctx.db.get_patch_diffs(patchset_id).await {
            Ok(d) => d,
            Err(e) => {
                error!("Failed to fetch diffs for {}: {}", patchset_id, e);
                Self::mark_patchset_failed_unless_cancelled(
                    &ctx.db,
                    patchset_id,
                    &format!("Failed to fetch patch diffs: {e:#}"),
                )
                .await;
                return;
            }
        };

        // patches_json for input payload (contains all patches)
        let patches_json: Vec<_> = diffs
            .iter()
            .map(|(_id, idx, diff, subj, auth, date, msg_id)| {
                let is_sha = msg_id.len() == 40 && msg_id.chars().all(|c| c.is_ascii_hexdigit());
                json!({
                    "index": idx,
                    "diff": diff,
                    "subject": subj,
                    "author": auth,
                    "date": date,
                    "message_id": msg_id,
                    "commit_id": if is_sha { Some(msg_id) } else { None }
                })
            })
            .collect();

        // Determine Baseline Candidates and check patchset size limits
        let mut all_files = Vec::new();

        for p in patches_json.iter() {
            if let Some(diff_str) = p["diff"].as_str() {
                let files = extract_files_from_diff(diff_str);
                all_files.extend(files);
            }
        }

        all_files.sort();
        all_files.dedup();

        let body_msg_id = patchset
            .message_id
            .as_deref()
            .or_else(|| patches_json.first().and_then(|p| p["message_id"].as_str()));
        let body = match body_msg_id {
            Some(mid) => match ctx.db.get_message_body(mid).await {
                Ok(b) => b,
                Err(e) => {
                    error!(
                        "Failed to fetch message body {} for patchset {}: {}",
                        mid, patchset_id, e
                    );
                    Self::mark_patchset_failed_unless_cancelled(
                        &ctx.db,
                        patchset_id,
                        &format!("Failed to fetch message body {mid}: {e:#}"),
                    )
                    .await;
                    return;
                }
            },
            None => None,
        };
        let subject = patchset.subject.clone().unwrap_or("Unknown".to_string());
        // A baseline recorded before ingestion required an object ID may be
        // anything, and anything else resolves nothing, so the series is
        // reviewed on the candidates it would have had without it.
        let forced_baseline = match patchset.baseline_id {
            Some(bid) => match ctx.db.get_baseline_commit(bid).await {
                Ok(Some(commit)) => CommitId::parse(&commit).or_else(|| {
                    warn!(
                        "Ignoring forced baseline of patchset {}: not a commit ID",
                        patchset_id
                    );
                    None
                }),
                Ok(None) => None,
                Err(e) => {
                    error!(
                        "Failed to fetch baseline {} for patchset {}: {}",
                        bid, patchset_id, e
                    );
                    Self::mark_patchset_failed_unless_cancelled(
                        &ctx.db,
                        patchset_id,
                        &format!("Failed to fetch baseline {bid}: {e:#}"),
                    )
                    .await;
                    return;
                }
            },
            None => None,
        };
        let candidates = if let Some(commit) = forced_baseline {
            debug!(
                "Using forced baseline commit {} from ingestion for patchset {}",
                commit, patchset_id
            );
            vec![BaselineResolution::Commit(commit)]
        } else {
            let policy = match EmailPolicyConfig::load_async(&ctx.settings.review.email_policy_path)
                .await
            {
                Ok(p) => Some(p),
                Err(e) => {
                    warn!(
                        "Failed to load mailing list policy for baseline resolution of patchset {}: {}",
                        patchset_id, e
                    );
                    None
                }
            };
            let mut recipients: Vec<String> = match ctx.db.get_patchset_gate_info(patchset_id).await
            {
                Ok(Some(info)) => [&info.to_recipients, &info.cc_recipients]
                    .into_iter()
                    .flat_map(|list| {
                        crate::patch::split_address_list(list.as_deref().unwrap_or_default())
                    })
                    .collect(),
                Ok(None) => Vec::new(),
                Err(e) => {
                    warn!(
                        "Failed to load patchset {} recipients for baseline resolution: {}",
                        patchset_id, e
                    );
                    Vec::new()
                }
            };
            if recipients.is_empty()
                && let Some(mid) = body_msg_id
                && let Ok(Some(msg)) = ctx.db.get_message_details_by_msgid(mid).await
            {
                recipients.extend(crate::patch::split_address_list(
                    msg.to.as_deref().unwrap_or_default(),
                ));
                recipients.extend(crate::patch::split_address_list(
                    msg.cc.as_deref().unwrap_or_default(),
                ));
            }
            ctx.baseline_registry
                .resolve_candidates_with_policy(
                    &all_files,
                    &subject,
                    body.as_deref(),
                    policy.as_ref(),
                    &recipients,
                )
                .await
        };

        // 1. Find a working baseline (apply series)
        let baseline_started = std::time::Instant::now();
        let baseline_outcome = Self::prepare_baseline_worktree_with_failures(
            &ctx,
            patchset_id,
            &candidates,
            &diffs,
            patchset.message_id.as_deref(),
            body.as_deref(),
        )
        .await;
        crate::metrics::observe_git_op(
            crate::metrics::GitOpKind::Baseline,
            baseline_started.elapsed(),
        );
        let found_baseline = baseline_outcome.found;
        let patch_commits = baseline_outcome.patch_commits;
        let logs = baseline_outcome.logs_json;
        let apply_failure_summaries = baseline_outcome.failure_summaries;

        let prompts_hash = Some(env!("GIT_HASH"));

        // Save findings to patchset
        if let Some((baseline_id, worktree, review_baseline)) = found_baseline {
            match Self::check_patchset_claim_active_with_retry(&ctx.db, patchset_id).await {
                Ok(true) => {}
                Ok(false) => {
                    debug!(
                        "Patchset {} was cancelled or superseded during baseline preparation, aborting",
                        patchset_id
                    );
                    if let Err(e) = worktree.remove().await {
                        warn!(
                            "Failed to remove worktree after patchset {} cancellation: {}",
                            patchset_id, e
                        );
                    }
                    let _ = ctx.db.release_patchset_claim().await;
                    return;
                }
                Err(e) => {
                    error!(
                        "Failed to verify active claim after baseline preparation for patchset {}: {}",
                        patchset_id, e
                    );
                    if let Err(rm_err) = worktree.remove().await {
                        warn!(
                            "Failed to remove worktree after patchset {} error: {}",
                            patchset_id, rm_err
                        );
                    }
                    Self::mark_patchset_failed_unless_cancelled(
                        &ctx.db,
                        patchset_id,
                        &format!(
                            "Failed to verify the review claim after baseline preparation: {e:#}"
                        ),
                    )
                    .await;
                    return;
                }
            }

            if let Err(e) = ctx
                .db
                .update_patchset_baseline_info(
                    patchset_id,
                    Some(baseline_id),
                    Some(ctx.settings.ai.model.as_str()),
                    prompts_hash,
                    Some(logs.as_str()),
                    Some(ctx.settings.ai.provider.as_str()),
                )
                .await
            {
                warn!(
                    "Failed to update baseline info for patchset {}: {}",
                    patchset_id, e
                );
            }

            ctx.worker_overrides.related_preexisting =
                Self::related_preexisting_gate(&ctx, &patchset).await;

            let previous_patchset = ctx.db.get_previous_patchset_id(patchset_id).await;
            // False once either lookup below fails. An empty context map
            // then means "unknown", not "no prior feedback".
            let mut prior_feedback_known = previous_patchset.is_ok();
            let has_ancestor = previous_patchset.ok().flatten().is_some();
            let prior_contexts = if has_ancestor {
                let registry = crate::forge::ForgeRegistry::builtins();
                if ctx.settings.forge.enabled
                    && let Some(mr_url) = patchset.mr_url.as_deref()
                    && let Some(pr_number) = patchset.mr_number
                    && let Some((provider, repo)) = registry.request_target(mr_url, pr_number)
                {
                    let fw = crate::worker::forge::ForgeWorker::new(
                        ctx.db.clone(),
                        ctx.settings.forge.clone(),
                        1,
                    );
                    if let Err(e) = fw.sync_pr_feedback(provider, &repo, pr_number).await {
                        warn!(
                            "Best-effort forge feedback sync failed for {}#{}: {}",
                            repo, pr_number, e
                        );
                        // The context below is then built without the
                        // comments this sync would have stored.
                        prior_feedback_known = false;
                    }
                } else if ctx.settings.forge.enabled
                    && (patchset.mr_url.is_some() || patchset.mr_number.is_some())
                {
                    prior_feedback_known = false;
                }

                let forge = &ctx.settings.forge;
                let prior_opts = crate::db::PriorContextOptions {
                    repo_path: Some(&worktree.repo_path),
                    baseline_commit: Some(review_baseline.as_str()),
                    maintainers: None,
                    project: ctx.settings.project.kind.unwrap_or_default(),
                    forge_provider: forge.provider.as_deref().filter(|_| forge.enabled),
                    forge_bot_login: forge.bot_login.as_deref(),
                };
                match ctx
                    .db
                    .build_prior_version_contexts_with(patchset_id, &prior_opts)
                    .await
                {
                    Ok(map) => map,
                    Err(e) => {
                        warn!(
                            "Failed to build prior version contexts for patchset {}: {}",
                            patchset_id, e
                        );
                        prior_feedback_known = false;
                        std::collections::HashMap::new()
                    }
                }
            } else {
                std::collections::HashMap::new()
            };
            if !prior_feedback_known && ctx.settings.review.skip_unchanged_clean {
                // may_inherit_clean_verdict reads a patch with no context
                // as one that needs no prior-feedback audit. That is not
                // known here, so no patch of this series inherits. The
                // context holds this patchset's own copy of the settings.
                warn!(
                    "Prior feedback for patchset {} could not be read; reviewing every patch in full",
                    patchset_id
                );
                ctx.settings.review.skip_unchanged_clean = false;
            }

            // patches_json for input payload (contains all patches)
            let patches_json: Vec<_> = diffs
                .iter()
                .map(|(id, idx, diff, subj, auth, date, msg_id)| {
                    let resolved_sha = patch_commits.get(idx);
                    let is_msg_sha =
                        msg_id.len() == 40 && msg_id.chars().all(|c| c.is_ascii_hexdigit());

                    let commit_id = if let Some(sha) = resolved_sha {
                        Some(sha.as_str())
                    } else if is_msg_sha {
                        Some(msg_id.as_str())
                    } else {
                        None
                    };

                    json!({
                        "index": idx,
                        "diff": diff,
                        "subject": subj,
                        "author": auth,
                        "date": date,
                        "message_id": msg_id,
                        "commit_id": commit_id,
                        "prior_version_context": prior_contexts.get(id),
                    })
                })
                .collect();

            let patchset_msg_id = patchset
                .message_id
                .clone()
                .or_else(|| {
                    patches_json
                        .first()
                        .and_then(|p| p["message_id"].as_str().map(|s| s.to_string()))
                })
                .unwrap_or_default();

            let known_disclosures = Self::known_related_disclosures(&ctx, &diffs).await;
            let candidate_bugs = Self::candidate_related_bugs(&ctx, &diffs).await;
            let input_payload = json!({
                "id": patchset_id,
                "message_id": patchset_msg_id,
                "subject": patchset.subject.clone().unwrap_or("Unknown".to_string()),
                "patches": patches_json,
                "known_disclosures": known_disclosures,
                "candidate_bugs": candidate_bugs,
            });

            let skip_filters: Vec<String> = patchset
                .skip_filters
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let only_filters: Vec<String> = patchset
                .only_filters
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();

            let compile_glob = |pattern: &str| -> regex::Regex {
                let mut re = String::from("^");
                for c in pattern.chars() {
                    match c {
                        '*' => re.push_str(".*"),
                        '?' => re.push('.'),
                        '.' | '+' | '(' | ')' | '|' | '^' | '$' | '[' | ']' | '{' | '}' | '\\' => {
                            re.push('\\');
                            re.push(c);
                        }
                        _ => re.push(c),
                    }
                }
                re.push('$');
                regex::Regex::new(&re).unwrap_or_else(|_| regex::Regex::new("a^").unwrap())
            };

            let skip_regexes: Vec<_> = skip_filters.iter().map(|f| compile_glob(f)).collect();
            let only_regexes: Vec<_> = only_filters.iter().map(|f| compile_glob(f)).collect();

            // 2. Run Reviews
            let mut review_success = true; // Optimistic
            let mut patch_failures: Vec<String> = Vec::new();
            let mut failed_patch_indices: Vec<i64> = Vec::new();

            let mut valid_jobs = Vec::new();

            for (patch_id, index, diff, _subj, _auth, _date, _msg_id) in &diffs {
                if ctx.worker_overrides.skip_patch_ids.contains(patch_id) {
                    debug!(
                        "Skipping non-target benchmark patch {}/{}",
                        patchset_id, index
                    );
                    continue;
                }

                let mut should_skip = false;

                // Opt-out logic
                if skip_regexes.iter().any(|re| re.is_match(_subj)) {
                    debug!(
                        "Skipping patch {}/{} (subject matches skip filter)",
                        patchset_id, index
                    );
                    should_skip = true;
                }

                // Opt-in logic (if only_filters is not empty, subject MUST match at least one)
                if !should_skip
                    && !only_regexes.is_empty()
                    && !only_regexes.iter().any(|re| re.is_match(_subj))
                {
                    debug!(
                        "Skipping patch {}/{} (subject does not match any only filter)",
                        patchset_id, index
                    );
                    should_skip = true;
                }

                if !should_skip {
                    let mut unique_patch_files = extract_files_from_diff(diff);
                    unique_patch_files.sort();
                    unique_patch_files.dedup();
                    let patch_files_count = unique_patch_files.len();

                    let patch_lines_changed = diff
                        .lines()
                        .filter(|line| {
                            (line.starts_with('+') && !line.starts_with("+++"))
                                || (line.starts_with('-') && !line.starts_with("---"))
                        })
                        .count();

                    if patch_lines_changed > ctx.settings.review.max_lines_changed
                        || patch_files_count > ctx.settings.review.max_files_touched
                    {
                        debug!(
                            "Skipping patch {}/{} (exceeds size limits: {} lines, {} files)",
                            patchset_id, index, patch_lines_changed, patch_files_count
                        );
                        should_skip = true;
                    }
                }

                if should_skip {
                    if let Err(e) = ctx.db.update_patch_status(*patch_id, "Skipped").await {
                        warn!(
                            "Failed to mark patch {} as Skipped for patchset {}: {}",
                            patch_id, patchset_id, e
                        );
                    }
                    continue;
                }
                let commit_sha = patch_commits.get(index).cloned();

                valid_jobs.push(ValidJob {
                    patch_id: *patch_id,
                    index: *index,
                    commit_sha,
                    diff: diff.to_string(),
                });
            }

            // Reverse so that pop() processes in the original order (index 1 first)
            valid_jobs.reverse();
            let total_valid = valid_jobs.len();
            let valid_jobs_queue = Arc::new(tokio::sync::Mutex::new(valid_jobs));
            let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut handles = Vec::new();
            let baseline_ref_str = review_baseline;

            // Try concurrent processing using extra available permits in the semaphore
            if total_valid > 1 {
                let worktree_path = worktree.path.clone();
                while let Ok(permit) = ctx.semaphore.clone().try_acquire_owned() {
                    let queue = valid_jobs_queue.clone();
                    let aborted_clone = aborted.clone();
                    let ctx_clone = ctx.clone();
                    let input_payload_clone = input_payload.clone();
                    let prompts_hash_clone = prompts_hash.map(|s| s.to_string());
                    let baseline_ref_clone = baseline_ref_str.to_string();
                    let baseline_id_clone = baseline_id;
                    let embargo_until_clone = patchset.embargo_until;
                    let worktree_path_clone = worktree_path.clone();

                    let handle = ctx.review_tasks.spawn(async move {
                        let failures = Self::drain_review_queue(
                            &ctx_clone,
                            &queue,
                            &aborted_clone,
                            patchset_id,
                            &baseline_ref_clone,
                            Some(baseline_id_clone),
                            &input_payload_clone,
                            prompts_hash_clone.as_deref(),
                            &worktree_path_clone, // Reuse the single worktree!
                            embargo_until_clone,
                        )
                        .await;
                        drop(permit);
                        failures
                    });
                    handles.push(AbortOnDropHandle::new(handle));

                    // Don't spawn more workers than remaining jobs
                    let remaining = {
                        let q = valid_jobs_queue.lock().await;
                        q.len()
                    };
                    if remaining <= handles.len() {
                        break;
                    }
                }
            }

            // Main worker loop uses the existing worktree
            for (idx_opt, msg) in Self::drain_review_queue(
                &ctx,
                &valid_jobs_queue,
                &aborted,
                patchset_id,
                &baseline_ref_str,
                Some(baseline_id),
                &input_payload,
                prompts_hash,
                &worktree.path,
                patchset.embargo_until,
            )
            .await
            {
                if let Some(idx) = idx_opt {
                    failed_patch_indices.push(idx);
                }
                patch_failures.push(msg);
            }

            for handle in handles {
                match handle.await {
                    Ok(failures) => {
                        for (idx_opt, msg) in failures {
                            if let Some(idx) = idx_opt {
                                failed_patch_indices.push(idx);
                            }
                            patch_failures.push(msg);
                        }
                    }
                    Err(e) => {
                        error!("Review worker tokio task crashed/panicked: {}", e);
                        patch_failures.push(format!("review worker crashed: {e}"));
                    }
                }
            }

            if !patch_failures.is_empty() {
                review_success = false;
            }

            // Cleanup worktree here since we kept it alive for reuse
            if let Err(e) = worktree.remove().await {
                warn!(
                    "Failed to remove worktree for patchset {}: {}",
                    patchset_id, e
                );
            }

            if aborted.load(std::sync::atomic::Ordering::SeqCst) {
                let current_status = ctx.db.get_patchset_status(patchset_id).await.ok().flatten();
                info!(
                    "Patchset {} was cancelled or superseded during review (status={:?}), preserving status",
                    patchset_id, current_status
                );
            } else {
                if !review_success
                    && let Err(e) = Self::fail_orphaned_in_review_rows_with_retry(
                        &ctx.db,
                        patchset_id,
                        "Review failed before completion",
                    )
                    .await
                {
                    warn!(
                        "Failed to clean up orphaned In Review rows for patchset {}: {}",
                        patchset_id, e
                    );
                }

                let final_status = if review_success {
                    ReviewStatus::Reviewed.as_str()
                } else {
                    ReviewStatus::Failed.as_str()
                };
                let failed_reason = (!patch_failures.is_empty())
                    .then(|| summarize_patch_failures(&patch_failures, total_valid));

                match Self::complete_patchset_review_status_with_retry(
                    &ctx.db,
                    patchset_id,
                    final_status,
                    failed_reason.as_deref(),
                )
                .await
                {
                    Ok(true) => {
                        info!(
                            "Completed review for patchset {} (status: {})",
                            patchset_id, final_status
                        );
                        let now_ts = chrono::Utc::now().timestamp();
                        if let Some(ps_date) = patchset.date.filter(|&d| d > 0) {
                            let turnaround = now_ts.saturating_sub(ps_date).max(0) as u64;
                            crate::metrics::observe_patchset_turnaround(
                                std::time::Duration::from_secs(turnaround),
                            );
                        }
                        let embargo_known = match ctx
                            .db
                            .get_patchset_embargo_until(patchset_id)
                            .await
                        {
                            Ok(fresh) => {
                                patchset.embargo_until = fresh;
                                true
                            }
                            Err(e) => {
                                error!(
                                    "Failed to refresh embargo_until on completion for patchset {}; skipping post-review rollups and notifications to avoid leaking an embargo: {}",
                                    patchset_id, e
                                );
                                false
                            }
                        };
                        if embargo_known
                            && patchset.embargo_until.is_none_or(|u| u <= now_ts)
                            && let Err(e) =
                                ctx.db.record_patchset_release_rollups(patchset_id).await
                        {
                            warn!(
                                "Failed to record release rollups for patchset {}: {}",
                                patchset_id, e
                            );
                        }
                        if embargo_known
                            && let Err(e) = Self::queue_forge_pr_comment(
                                &ctx.db,
                                &ctx.settings,
                                &patchset,
                                &diffs,
                            )
                            .await
                        {
                            error!(
                                "Failed to queue forge PR comment for patchset {}: {}",
                                patchset_id, e
                            );
                        }

                        // The row was read when the review was claimed and
                        // still says In Review. queue_patchset_notifications
                        // queues only for a Reviewed patchset, so hand it the
                        // status that was just written.
                        let completed = PatchsetRow {
                            status: Some(final_status.to_string()),
                            ..patchset.clone()
                        };
                        if embargo_known {
                            if review_success {
                                if completed.embargo_until.is_some() {
                                    if let Err(e) =
                                        Self::release_patchset_results(&ctx, &completed).await
                                    {
                                        error!(
                                            "Failed to release clean patchset {} immediately: {}",
                                            patchset_id, e
                                        );
                                    }
                                } else if diffs.len() > 1
                                    && let Err(e) =
                                        Self::queue_patchset_summary_email(&ctx, &completed).await
                                {
                                    error!(
                                        "Failed to queue series summary email for patchset {}: {}",
                                        patchset_id, e
                                    );
                                }
                            } else if let Err(e) = Self::queue_patchset_failure_email(
                                &ctx,
                                &completed,
                                PatchsetFailureNotice::ReviewFailed {
                                    total_patches: diffs.len(),
                                    failed_patch_indices: &failed_patch_indices,
                                },
                            )
                            .await
                            {
                                error!(
                                    "Failed to queue failure notification email for patchset {}: {}",
                                    patchset_id, e
                                );
                            }
                        }
                    }
                    Ok(false) => {
                        info!(
                            "Patchset {} was cancelled or superseded before final status transition, skipping post-review actions",
                            patchset_id,
                        );
                    }
                    Err(e) => {
                        warn!(
                            "Failed to update patchset {} status to {}: {}",
                            patchset_id, final_status, e
                        );
                    }
                }
            }
        } else {
            // No baseline found
            warn!("No working baseline found for patchset {}", patchset_id);
            if let Err(e) = ctx
                .db
                .update_patchset_baseline_info(
                    patchset_id,
                    None,
                    Some(ctx.settings.ai.model.as_str()),
                    prompts_hash,
                    Some(logs.as_str()),
                    Some(ctx.settings.ai.provider.as_str()),
                )
                .await
            {
                warn!(
                    "Failed to record missing baseline info for patchset {}: {}",
                    patchset_id, e
                );
            }

            match Self::complete_failed_to_apply_or_requeue_with_retry(
                &ctx.db,
                patchset_id,
                patchset.message_id.as_deref(),
                &subject,
                body.is_some(),
            )
            .await
            {
                Ok(crate::db::FailedToApplyOutcome::MarkedFailedToApply) => {
                    let failed_ps = PatchsetRow {
                        status: Some(ReviewStatus::FailedToApply.as_str().to_string()),
                        ..patchset.clone()
                    };
                    if let Err(e) = Self::queue_patchset_failure_email(
                        &ctx,
                        &failed_ps,
                        PatchsetFailureNotice::ApplyFailed {
                            total_patches: diffs.len(),
                            attempts: &apply_failure_summaries,
                        },
                    )
                    .await
                    {
                        error!(
                            "Failed to queue apply-failure notification email for patchset {}: {}",
                            patchset_id, e
                        );
                    }
                    crate::metrics::inc_review_completed(
                        crate::metrics::ReviewOutcomeMetric::FailedToApply,
                    );
                    let now_ts = chrono::Utc::now().timestamp();
                    if let Some(ps_date) = patchset.date.filter(|&d| d > 0) {
                        let turnaround = now_ts.saturating_sub(ps_date).max(0) as u64;
                        crate::metrics::observe_patchset_turnaround(
                            std::time::Duration::from_secs(turnaround),
                        );
                    }
                    match ctx.db.get_patchset_embargo_until(patchset_id).await {
                        Ok(fresh) => {
                            patchset.embargo_until = fresh;
                            if patchset.embargo_until.is_none_or(|u| u <= now_ts)
                                && let Err(e) =
                                    ctx.db.record_patchset_release_rollups(patchset_id).await
                            {
                                warn!(
                                    "Failed to record FailedToApply rollups for patchset {}: {}",
                                    patchset_id, e
                                );
                            }
                        }
                        Err(e) => error!(
                            "Failed to refresh embargo_until on apply failure for patchset {}; skipping release rollups: {}",
                            patchset_id, e
                        ),
                    }
                }
                Ok(crate::db::FailedToApplyOutcome::RequeuedForLateCover) => {
                    info!(
                        "Patchset {} received a late cover letter with baseline/prerequisite metadata during apply; requeued to Pending",
                        patchset_id
                    );
                }
                Ok(crate::db::FailedToApplyOutcome::Superseded) => {
                    info!(
                        "Patchset {} was cancelled or superseded during baseline search, preserving status",
                        patchset_id
                    );
                }
                Err(e) => {
                    error!(
                        "Failed to mark patchset {} as FailedToApply: {}",
                        patchset_id, e
                    );
                }
            }
        }

        let _ = ctx.db.release_patchset_claim().await;

        if let Some(stats) = ctx.provider.cache_stats() {
            let total_hits = stats.hits_this_session + stats.hits_prev_session;
            let total_tokens = stats.tokens_saved_this_session + stats.tokens_saved_prev_session;
            if total_hits > 0 {
                debug!(
                    "Patchset {} cache summary — {} hits ({} this session, {} previous), {} tokens saved ({} this session, {} previous)",
                    patchset_id,
                    total_hits,
                    stats.hits_this_session,
                    stats.hits_prev_session,
                    total_tokens,
                    stats.tokens_saved_this_session,
                    stats.tokens_saved_prev_session,
                );
            }
        }
    }

    async fn apply_prerequisites(
        worktree: &GitWorktree,
        prerequisites: &[PrerequisitePatch],
        baseline_sha: &str,
        logs: &mut String,
    ) -> Result<String> {
        let mut review_baseline_sha = baseline_sha.to_string();

        for prerequisite in prerequisites {
            let mbox = git_am_message(
                &prerequisite.author,
                prerequisite.date,
                &prerequisite.subject,
                &prerequisite.diff,
            )
            .with_context(|| {
                format!(
                    "Failed to format prerequisite {} ({})",
                    prerequisite.git_patch_id, prerequisite.message_id
                )
            })?;
            worktree.apply_patch(&mbox).await.map_err(|e| {
                anyhow!(
                    "Prerequisite {} ({}) failed to apply: {}",
                    prerequisite.git_patch_id,
                    prerequisite.message_id,
                    e
                )
            })?;

            let sha = get_commit_hash(&worktree.path, "HEAD").await.map_err(|e| {
                anyhow!(
                    "Failed to resolve HEAD after prerequisite {} ({}): {}",
                    prerequisite.git_patch_id,
                    prerequisite.message_id,
                    e
                )
            })?;
            logs.push_str(&format!(
                "Applied prerequisite {} ({}) as {}.\n",
                prerequisite.git_patch_id, prerequisite.message_id, sha
            ));
            review_baseline_sha = sha;
        }

        Ok(review_baseline_sha)
    }

    /// Fetch an explicit base-commit that the object store is missing.
    ///
    /// Returns the resolved SHA, or the error of the last resolution attempt.
    async fn fetch_missing_commit(
        repo_path: &Path,
        mainline_remote: Option<&str>,
        sha: &CommitId,
        candidates: &[BaselineResolution],
    ) -> Result<String> {
        // A base-commit that is already merged upstream comes straight from
        // the mainline remote. Without an identified mainline (for example an
        // OpenJDK checkout whose origin is a non-trunk fork) there is no
        // trusted remote to ask.
        if let Some(mainline_remote) = mainline_remote {
            Self::try_fetch(repo_path, &["fetch", mainline_remote, sha.as_str()]).await;
            if let Ok(resolved) = get_commit_hash(repo_path, sha.as_str()).await {
                return Ok(resolved);
            }

            // b4 can emit annotated tag object SHAs as base-commit (e.g. the tag
            // object for v7.2-rc2). Those aren't fetchable by SHA, so pull tags
            // from the mainline remote and retry.
            Self::try_fetch(repo_path, &["fetch", mainline_remote, "--tags"]).await;
            if let Ok(resolved) = get_commit_hash(repo_path, sha.as_str()).await {
                return Ok(resolved);
            }
        }

        // What is left is a base-commit that only exists in the tree the
        // series was built on.  Those trees are candidates for this series
        // already, so ask each of them for that one commit.  Asking by SHA
        // keeps the cost proportional to what is missing, needs no remote to
        // be configured, takes no per-remote lock, and leaves the fetch
        // schedule and the failure backoff of ensure_remote untouched for the
        // candidate loop that follows.
        //
        // One budget covers the whole search, so a base-commit no tree has
        // costs a bounded wait however many trees the series touches.
        let deadline = Instant::now() + FETCH_TIMEOUT;
        // The mainline remote answered above, and a candidate tree can carry
        // its local name, so recognise it by URL.
        let mainline_url = match mainline_remote {
            Some(mainline_remote) => crate::git_cmd::in_dir_async(repo_path)
                .args(["remote", "get-url", "--end-of-options", mainline_remote])
                .kill_on_drop(true)
                .output()
                .await
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string()),
            None => None,
        };

        let mut asked: Vec<(&str, &str)> = Vec::new();
        for candidate in candidates {
            let BaselineResolution::RemoteTarget { url, name, .. } = candidate else {
                continue;
            };
            // One tree reaches the candidate list once per branch it offers.
            if Some(url.as_str()) == mainline_url.as_deref()
                || asked.iter().any(|(_, seen)| *seen == url.as_str())
            {
                continue;
            }
            let budget = deadline.saturating_duration_since(Instant::now());
            if budget.is_zero() {
                break;
            }
            asked.push((name, url));

            // upload-pack serves an object nothing advertises only over
            // protocol v2, and the fetch writes no FETCH_HEAD so that
            // concurrent reviews of the same repository do not serialise on
            // its lock.
            Self::try_fetch_within(
                repo_path,
                &[
                    "-c",
                    "protocol.version=2",
                    "fetch",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--end-of-options",
                    url,
                    sha.as_str(),
                ],
                budget,
            )
            .await;
            if let Ok(resolved) = get_commit_hash(repo_path, sha.as_str()).await {
                debug!("Fetched base-commit {} from {}", sha, name);
                return Ok(resolved);
            }
        }

        // Name what was asked, and claim no more than that: a fetch that
        // times out or is refused says nothing about the tree holding the
        // commit.  The baseline log is what a maintainer reads to find out
        // why their base-commit was ignored.
        get_commit_hash(repo_path, sha.as_str()).await.map_err(|e| {
            let mut sources: Vec<&str> = mainline_remote.into_iter().collect();
            sources.extend(asked.iter().map(|(name, _)| *name));
            if sources.is_empty() {
                e
            } else {
                anyhow!("{} (not obtained from {})", e, sources.join(", "))
            }
        })
    }

    /// Run a fetch bounded by the default budget.
    async fn try_fetch(repo_path: &Path, args: &[&str]) {
        Self::try_fetch_within(repo_path, args, FETCH_TIMEOUT).await
    }

    /// Run a bounded fetch, ignoring its outcome: callers judge the result by
    /// resolving the revision they are after.
    async fn try_fetch_within(repo_path: &Path, args: &[&str], timeout: Duration) {
        let _ = tokio::time::timeout(
            timeout,
            crate::git_cmd::in_dir_async(repo_path)
                .args(crate::git_ops::GIT_PROTOCOL_RESTRICTIONS)
                .args(args)
                .kill_on_drop(true)
                .output(),
        )
        .await;
    }

    #[cfg(test)]
    async fn prepare_baseline_worktree(
        ctx: &ReviewContext,
        patchset_id: i64,
        candidates: &[BaselineResolution],
        diffs: &[(i64, i64, String, String, String, i64, String)],
        target_message_id: Option<&str>,
        prerequisite_metadata: Option<&str>,
    ) -> (
        Option<(i64, GitWorktree, String)>,
        HashMap<i64, String>,
        String,
    ) {
        let out = Self::prepare_baseline_worktree_with_failures(
            ctx,
            patchset_id,
            candidates,
            diffs,
            target_message_id,
            prerequisite_metadata,
        )
        .await;
        (out.found, out.patch_commits, out.logs_json)
    }

    async fn prepare_baseline_worktree_with_failures(
        ctx: &ReviewContext,
        patchset_id: i64,
        candidates: &[BaselineResolution],
        diffs: &[(i64, i64, String, String, String, i64, String)],
        target_message_id: Option<&str>,
        prerequisite_metadata: Option<&str>,
    ) -> BaselineWorktreeOutcome {
        let mut attempts: Vec<BaselineAttempt> = Vec::new();
        let mut failure_summaries: Vec<crate::email_text::ApplyFailureSummary> = Vec::new();
        let total_parts = diffs.len();
        let prerequisites = match resolve_prerequisites_from_lore(
            &ctx.db,
            patchset_id,
            target_message_id,
            prerequisite_metadata.unwrap_or_default(),
        )
        .await
        {
            Ok(patches) => patches,
            Err(e) => {
                let message = format!(
                    "Failed to resolve prerequisites: {}\n",
                    redact_secret(&format!("{e:#}")),
                );
                warn!("{}", message.trim());
                attempts.push(BaselineAttempt {
                    baseline: "prerequisites".to_string(),
                    status: "Failed".to_string(),
                    log: message,
                });
                Vec::new()
            }
        };
        let repo_path = PathBuf::from(&ctx.settings.git.repository_path);
        let mainline_remote = ctx.baseline_registry.mainline_remote_name();
        let mut tested_shas = std::collections::HashSet::new();

        // A candidate already merged into mainline goes to the back of the
        // queue, flagged so that it is not deferred a second time.
        let mut queue: std::collections::VecDeque<(&BaselineResolution, bool)> =
            candidates.iter().map(|c| (c, false)).collect();

        while let Some((candidate, deferred)) = queue.pop_front() {
            let baseline_ref = candidate.as_str();
            let mut current_log = format!("Trying baseline: {}\n", baseline_ref);
            let mut current_status = "Failed".to_string();

            // Check remote: ensure configured locally without blocking on routine network sync.
            // If local refs exist, ensure_remote_if_missing skips network I/O completely,
            // relying on background sync workers to keep them fresh.
            if let BaselineResolution::RemoteTarget { url, name, .. } = candidate
                && let Err(e) =
                    crate::git_ops::ensure_remote_if_missing(&repo_path, name, url, None).await
            {
                let msg = format!("Failed to set up remote {}: {}\n", name, e);
                current_log.push_str(&msg);
                error!("{}", msg.trim());
                attempts.push(BaselineAttempt {
                    baseline: baseline_ref.clone(),
                    status: current_status,
                    log: current_log,
                });
                failure_summaries.push(crate::email_text::ApplyFailureSummary {
                    baseline: baseline_ref,
                    outcome: crate::email_text::ApplyAttemptOutcome::BaselineUnavailable,
                });
                continue;
            }

            // Resolve SHA
            let resolved = match get_commit_hash(&repo_path, &baseline_ref).await {
                Ok(sha) => Ok(sha),
                Err(e) => match candidate {
                    BaselineResolution::Commit(sha_str) => {
                        Self::fetch_missing_commit(&repo_path, mainline_remote, sha_str, candidates)
                            .await
                    }
                    _ => Err(e),
                },
            };
            let baseline_sha = match resolved {
                Ok(sha) => sha,
                Err(e) => {
                    let msg = format!("Failed to resolve baseline ref {}: {}\n", baseline_ref, e);
                    current_log.push_str(&msg);
                    attempts.push(BaselineAttempt {
                        baseline: baseline_ref.clone(),
                        status: current_status,
                        log: current_log,
                    });
                    failure_summaries.push(crate::email_text::ApplyFailureSummary {
                        baseline: baseline_ref,
                        outcome: crate::email_text::ApplyAttemptOutcome::BaselineUnavailable,
                    });
                    continue;
                }
            };

            if !deferred
                && ctx
                    .baseline_registry
                    .is_merged_default_head(candidate, &baseline_sha)
                    .await
                && let Some(mainline_ref) = ctx.baseline_registry.mainline_ref()
            {
                current_log.push_str(&format!(
                    "{} is already merged into {}; deferring it until \
                     the other candidates have been tried.\n",
                    baseline_sha, mainline_ref
                ));
                attempts.push(BaselineAttempt {
                    baseline: format!("{} ({})", baseline_ref, baseline_sha),
                    status: "Skipped".to_string(),
                    log: current_log,
                });
                queue.push_back((candidate, true));
                continue;
            }

            if !tested_shas.insert(baseline_sha.clone()) {
                debug!("Skipping duplicate baseline SHA {}", baseline_sha);
                continue;
            }

            let baseline_display = format!("{} ({})", baseline_ref, baseline_sha);
            current_log = format!("Trying baseline: {}\n", baseline_display);

            // Worktree (no initial file checkout: SHA fast paths and ToolBox
            // tools only read the git object store, and apply_patch/reset_hard
            // populate the tree lazily when git am is actually required).
            let worktree = match GitWorktree::new_no_checkout(
                &repo_path,
                &baseline_sha,
                ctx.settings.review.worktree_dir.as_deref().map(Path::new),
            )
            .await
            {
                Ok(wt) => wt,
                Err(e) => {
                    let msg = format!("Failed to create worktree: {}\n", e);
                    current_log.push_str(&msg);
                    attempts.push(BaselineAttempt {
                        baseline: baseline_ref.clone(),
                        status: current_status,
                        log: current_log,
                    });
                    continue;
                }
            };

            // Populate the working tree up front when prerequisites exist so
            // local checkout errors (e.g. ENOSPC) are treated as worktree setup
            // failures rather than blaming the author's prerequisites.
            if !prerequisites.is_empty()
                && let Err(e) = worktree.ensure_checked_out().await
            {
                let msg = format!("Failed to check out worktree: {}\n", e);
                current_log.push_str(&msg);
                attempts.push(BaselineAttempt {
                    baseline: baseline_ref.clone(),
                    status: current_status,
                    log: current_log,
                });
                let wt_path = worktree.path.clone();
                if let Err(rm_err) = worktree.remove().await {
                    warn!(
                        "Failed to remove worktree {:?} after checkout failure: {}",
                        wt_path, rm_err
                    );
                }
                continue;
            }

            // Apply patches
            let mut patch_commits = HashMap::new();
            let mut application_failed = false;
            let mut checkout_failed = false;
            let mut apply_logs = String::new();
            let mut review_baseline_sha = baseline_sha.clone();
            let mut attempt_outcome: Option<crate::email_text::ApplyAttemptOutcome> = None;

            match Self::apply_prerequisites(
                &worktree,
                &prerequisites,
                &baseline_sha,
                &mut apply_logs,
            )
            .await
            {
                Ok(sha) => review_baseline_sha = sha,
                Err(e) => {
                    apply_logs.push_str(&format!("{e}\n"));
                    attempt_outcome =
                        Some(crate::email_text::ApplyAttemptOutcome::PrerequisitesFailed);
                    application_failed = true;
                }
            }

            for (i, (patch_id, index, diff, subject, author, date_ts, msg_id)) in
                diffs.iter().enumerate()
            {
                if application_failed {
                    break;
                }
                let mut applied = false;
                let mut fast_path_taken = false;

                // Optimization: If message_id is a valid SHA, just checkout it
                if msg_id.len() == 40 && msg_id.chars().all(|c| c.is_ascii_hexdigit()) {
                    let next_is_sha = diffs
                        .get(i + 1)
                        .map(|(_, _, _, _, _, _, next_msg)| {
                            next_msg.len() == 40 && next_msg.chars().all(|c| c.is_ascii_hexdigit())
                        })
                        .unwrap_or(true); // If there is no next item, we treat it as "safe to skip reset" (we are done)

                    if next_is_sha {
                        // Fast path: verify existence only, skip checkout
                        match get_commit_hash(&worktree.path, msg_id).await {
                            Ok(_) => {
                                applied = true;
                                fast_path_taken = true;
                            }
                            Err(e) => {
                                let msg = format!("Commit {} missing: {}\n", msg_id, e);
                                debug!("{}", msg);
                                apply_logs.push_str(&msg);
                            }
                        }
                    } else {
                        match worktree.reset_hard(msg_id).await {
                            Ok(_) => applied = true,
                            Err(e) => {
                                let msg = format!("Failed to reset hard to {}: {}\n", msg_id, e);
                                debug!("{}", msg);
                                apply_logs.push_str(&msg);
                            }
                        }
                    }
                }

                if !applied {
                    let mbox = match git_am_message(author, *date_ts, subject, diff) {
                        Ok(mbox) => mbox,
                        Err(e) => {
                            apply_logs.push_str(&format!(
                                "Patch {}/{} (ID: {}) has an invalid date: {}\n",
                                patchset_id, index, patch_id, e
                            ));
                            attempt_outcome =
                                Some(crate::email_text::ApplyAttemptOutcome::InvalidPatchDate {
                                    part_index: *index,
                                    total_parts,
                                });
                            application_failed = true;
                            break;
                        }
                    };

                    // Populate the working tree before git am so local checkout
                    // errors (e.g. ENOSPC) are not misclassified as PatchFailed.
                    if let Err(e) = worktree.ensure_checked_out().await {
                        let msg = format!("Failed to check out worktree: {}\n", e);
                        current_log.push_str(&msg);
                        checkout_failed = true;
                        application_failed = true;
                        break;
                    }

                    // Try git am
                    match worktree.apply_patch(&mbox).await {
                        Ok(()) => applied = true,
                        Err(e) => {
                            let reason = PatchApplyFailure::from_error(&e).public_message();
                            apply_logs.push_str(&format!("Patch application error: {}\n", reason));
                            attempt_outcome =
                                Some(crate::email_text::ApplyAttemptOutcome::PatchFailed {
                                    part_index: *index,
                                    total_parts,
                                    reason,
                                });
                        }
                    }
                }

                if applied {
                    if fast_path_taken {
                        patch_commits.insert(*index, msg_id.clone());
                    } else if let Ok(sha) = get_commit_hash(&worktree.path, "HEAD").await {
                        patch_commits.insert(*index, sha);
                    }
                } else {
                    let msg = format!(
                        "Patch {}/{} (ID: {}) failed to apply.\n",
                        patchset_id, index, patch_id
                    );
                    apply_logs.push_str(&msg);
                    application_failed = true;
                    break;
                }
            }

            if !application_failed {
                current_log.push_str(&apply_logs);
                current_log.push_str("Application successful.\n");
                current_status = "Applied".to_string();

                attempts.push(BaselineAttempt {
                    baseline: baseline_display.clone(),
                    status: current_status,
                    log: current_log,
                });

                // Create baseline in DB
                let baseline_id = {
                    let (repo_url, branch) = match candidate {
                        BaselineResolution::RemoteTarget { url, .. } => {
                            (Some(url.as_str()), Some(baseline_ref.as_str()))
                        }
                        _ => (None, Some(baseline_ref.as_str())),
                    };
                    ctx.db
                        .create_baseline(repo_url, branch, Some(&baseline_sha))
                        .await
                        .ok() // If fail, we just proceed. Better to have it.
                };

                // Serialize attempts to JSON
                let logs_json = serde_json::to_string(&attempts).unwrap_or_default();

                if let Some(bid) = baseline_id {
                    debug!(
                        "Baseline found for patchset {}: {} ({} attempts)",
                        patchset_id,
                        candidate.as_str(),
                        attempts.len()
                    );
                    return BaselineWorktreeOutcome {
                        found: Some((bid, worktree, review_baseline_sha)),
                        patch_commits,
                        logs_json,
                        failure_summaries,
                    };
                }
                // Fallback if DB insert fails, though unlikely
                // We still return success but maybe log error.
                // We do not continue loop as application succeeded.
                // Just return success without ID.
                // This path is tricky. Let's assume ID creation works or we fail this attempt.
                // If we fail, we clean up.
                // For now, let's treat it as success but maybe missing ID is fatal for `Some` return.
                // But `create_baseline` returns Result<i64>.
                // If it fails, we can't associate baseline.
                // Let's count it as failure.
                // Re-push attempt with failure.
                // Actually we already pushed "Applied".
                // Let's modify the last attempt status if we can't save to DB.
                if let Some(last) = attempts.last_mut() {
                    last.status = "DB Error".to_string();
                    last.log.push_str("Failed to record baseline in DB.\n");
                }
            } else {
                current_log.push_str(&apply_logs);
                if !checkout_failed {
                    current_log.push_str("Application failed.\n");
                }
                attempts.push(BaselineAttempt {
                    baseline: baseline_display.clone(),
                    status: current_status,
                    log: current_log,
                });
                if !checkout_failed {
                    failure_summaries.push(crate::email_text::ApplyFailureSummary {
                        baseline: baseline_ref,
                        outcome: attempt_outcome
                            .unwrap_or(crate::email_text::ApplyAttemptOutcome::BaselineUnavailable),
                    });
                }
            }

            // Clean up failed worktree
            let _ = worktree.remove().await;
        }

        let logs_json = serde_json::to_string(&attempts).unwrap_or_default();
        BaselineWorktreeOutcome {
            found: None,
            patch_commits: HashMap::new(),
            logs_json,
            failure_summaries,
        }
    }

    /// How many times a review completion or notification write is attempted
    /// before the failure is reported, and how long the first pause is; each
    /// later pause is a multiple of it.
    const DB_WRITE_ATTEMPTS: u32 = 3;
    const DB_WRITE_RETRY_PAUSE: Duration = Duration::from_millis(250);

    fn is_deleted_review_error(err: &anyhow::Error) -> bool {
        err.chain()
            .any(|cause| cause.to_string().contains("no longer exists"))
    }

    async fn check_patchset_claim_active_with_retry(
        db: &Database,
        patchset_id: i64,
    ) -> Result<bool> {
        let mut last_err = None;
        for attempt in 1..=Self::DB_WRITE_ATTEMPTS {
            match db.is_patchset_claim_active(patchset_id).await {
                Ok(active) => return Ok(active),
                Err(e) => {
                    warn!(
                        "Failed to check active claim for patchset {} (attempt {}/{}): {}",
                        patchset_id,
                        attempt,
                        Self::DB_WRITE_ATTEMPTS,
                        e
                    );
                    last_err = Some(e);
                    if attempt < Self::DB_WRITE_ATTEMPTS {
                        tokio::time::sleep(Self::DB_WRITE_RETRY_PAUSE * attempt).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            anyhow!(
                "patchset {} claim liveness check failed after retries",
                patchset_id
            )
        }))
    }

    async fn fail_orphaned_in_review_rows_with_retry(
        db: &Database,
        patchset_id: i64,
        reason: &str,
    ) -> Result<()> {
        let mut last_err = None;
        for attempt in 1..=Self::DB_WRITE_ATTEMPTS {
            match db.fail_orphaned_in_review_rows(patchset_id, reason).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!(
                        "Failed to fail orphaned In Review rows for patchset {} (attempt {}/{}): {}",
                        patchset_id,
                        attempt,
                        Self::DB_WRITE_ATTEMPTS,
                        e
                    );
                    last_err = Some(e);
                    if attempt < Self::DB_WRITE_ATTEMPTS {
                        tokio::time::sleep(Self::DB_WRITE_RETRY_PAUSE * attempt).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            anyhow!(
                "failing orphaned In Review rows for patchset {} failed",
                patchset_id
            )
        }))
    }

    async fn complete_failed_to_apply_or_requeue_with_retry(
        db: &Database,
        patchset_id: i64,
        started_cover_id: Option<&str>,
        started_subject: &str,
        started_had_body: bool,
    ) -> Result<crate::db::FailedToApplyOutcome> {
        let mut last_err = None;
        for attempt in 1..=Self::DB_WRITE_ATTEMPTS {
            match db
                .complete_failed_to_apply_or_requeue(
                    patchset_id,
                    started_cover_id,
                    started_subject,
                    started_had_body,
                )
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err(e) => {
                    warn!(
                        "Failed to finalize Failed To Apply for patchset {} (attempt {}/{}): {}",
                        patchset_id,
                        attempt,
                        Self::DB_WRITE_ATTEMPTS,
                        e
                    );
                    last_err = Some(e);
                    if attempt < Self::DB_WRITE_ATTEMPTS {
                        tokio::time::sleep(Self::DB_WRITE_RETRY_PAUSE * attempt).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            anyhow!("patchset {} Failed To Apply completion failed", patchset_id)
        }))
    }

    async fn complete_patchset_review_status_with_retry(
        db: &Database,
        patchset_id: i64,
        status: &str,
        failed_reason: Option<&str>,
    ) -> Result<bool> {
        let mut last_err = None;
        for attempt in 1..=Self::DB_WRITE_ATTEMPTS {
            match db
                .complete_patchset_review(patchset_id, status, failed_reason)
                .await
            {
                Ok(updated) => return Ok(updated),
                Err(e) => {
                    warn!(
                        "Failed to complete patchset {} status as {} (attempt {}/{}): {}",
                        patchset_id,
                        status,
                        attempt,
                        Self::DB_WRITE_ATTEMPTS,
                        e
                    );
                    last_err = Some(e);
                    if attempt < Self::DB_WRITE_ATTEMPTS {
                        tokio::time::sleep(Self::DB_WRITE_RETRY_PAUSE * attempt).await;
                    }
                }
            }
        }
        Err(last_err
            .unwrap_or_else(|| anyhow!("patchset {} completion as {} failed", patchset_id, status)))
    }

    /// Writes a review's final status, retrying a few times in place.
    ///
    /// The shared SQLite connection can be briefly locked by another writer.
    /// Repeating this write is cheap; repeating the model run that produced
    /// the result is not, and would also duplicate the findings already
    /// attached to the review row. A failure that outlives the retries is
    /// returned to the caller, which leaves the review and the patch where a
    /// rerun picks them up rather than parking the patch on a terminal status.
    #[allow(clippy::too_many_arguments)]
    async fn complete_review_with_retry(
        ctx: &ReviewContext,
        review_id: i64,
        status: &str,
        result: &str,
        summary: Option<&str>,
        interaction_id: Option<&str>,
        inline_review: Option<&str>,
        logs: Option<&str>,
        model: Option<&str>,
    ) -> Result<()> {
        let mut last_err = None;
        for attempt in 1..=Self::DB_WRITE_ATTEMPTS {
            match ctx
                .db
                .complete_review_with_model(
                    review_id,
                    status,
                    result,
                    summary,
                    interaction_id,
                    inline_review,
                    logs,
                    model,
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if Self::is_deleted_review_error(&e) {
                        return Err(e);
                    }
                    warn!(
                        "Failed to complete review {} as {} (attempt {}/{}): {}",
                        review_id,
                        status,
                        attempt,
                        Self::DB_WRITE_ATTEMPTS,
                        e
                    );
                    last_err = Some(e);
                    if attempt < Self::DB_WRITE_ATTEMPTS {
                        tokio::time::sleep(Self::DB_WRITE_RETRY_PAUSE * attempt).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("review {} completion failed", review_id)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn queue_notifications_with_retry(
        ctx: &ReviewContext,
        patchset_id: i64,
        review_id: Option<i64>,
        patch_id: i64,
        patch_msg_id: &str,
        patchset_msg_id: &str,
        index: i64,
        inline_review: &str,
        findings: Option<&Vec<Value>>,
        summary: &str,
        defer_positive_to_series: bool,
    ) -> Result<()> {
        let mut last_err = None;
        for attempt in 1..=Self::DB_WRITE_ATTEMPTS {
            match Self::queue_notifications_for_patch(
                ctx,
                patchset_id,
                review_id,
                patch_id,
                patch_msg_id,
                patchset_msg_id,
                index,
                inline_review,
                findings,
                summary,
                defer_positive_to_series,
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!(
                        "Failed to queue notifications for patch {}/{} (ID: {}) (attempt {}/{}): {}",
                        patchset_id,
                        index,
                        patch_id,
                        attempt,
                        Self::DB_WRITE_ATTEMPTS,
                        e
                    );
                    last_err = Some(e);
                    if attempt < Self::DB_WRITE_ATTEMPTS {
                        tokio::time::sleep(Self::DB_WRITE_RETRY_PAUSE * attempt).await;
                    }
                }
            }
        }
        Err(last_err
            .unwrap_or_else(|| anyhow!("notification queueing failed"))
            .context(format!(
                "Failed to queue notifications for patch {}/{} (ID: {})",
                patchset_id, index, patch_id
            )))
    }

    /// Reserves the related pre-existing bugs the review of `patch_msg_id`
    /// reported, so no other review reports them too. With the feature off
    /// for this patchset, earlier unmailed reservations of the patch are
    /// dropped instead. A failure drops them as well: the email then goes
    /// out without related bugs rather than with stale ones.
    async fn reserve_related_preexisting(
        ctx: &ReviewContext,
        patchset_id: i64,
        patch_msg_id: &str,
        review: &Value,
    ) -> Vec<crate::db::PreexistingDisclosure> {
        let result = if ctx
            .worker_overrides
            .related_preexisting
            .min_severity()
            .is_some()
        {
            let candidates = crate::related_preexisting::disclosure_candidates(review);
            ctx.db
                .reserve_preexisting_disclosures(
                    patch_msg_id,
                    &candidates,
                    crate::related_preexisting::same_disclosed_bug,
                )
                .await
                .inspect(|won| {
                    if !candidates.is_empty() {
                        debug!(
                            "Reserved {} of {} related pre-existing bug(s) for {}",
                            won.len(),
                            candidates.len(),
                            patch_msg_id
                        );
                    }
                })
        } else {
            ctx.db
                .release_preexisting_reservations_for_patchset(patchset_id, patch_msg_id)
                .await
                .map(|_| Vec::new())
        };
        match result {
            Ok(won) => won,
            Err(e) => {
                warn!(
                    "Failed to reserve related pre-existing bugs for {}: {}",
                    patch_msg_id, e
                );
                if let Err(e) = ctx
                    .db
                    .release_preexisting_reservations_for_patchset(patchset_id, patch_msg_id)
                    .await
                {
                    warn!(
                        "Failed to drop related pre-existing reservations for {}: {}",
                        patch_msg_id, e
                    );
                }
                Vec::new()
            }
        }
    }

    /// Duplicate-check keys of the related pre-existing bugs already recorded
    /// in the files `diffs` touch, for the worker to skip. Unmailed
    /// reservations of these very patches (from an earlier run) are left out,
    /// since the review replaces them. Empty when the feature is off for the
    /// patchset or the lookup fails; the reservation re-checks everything.
    async fn known_related_disclosures(
        ctx: &ReviewContext,
        diffs: &[(i64, i64, String, String, String, i64, String)],
    ) -> Vec<crate::related_preexisting::BugKey> {
        if ctx
            .worker_overrides
            .related_preexisting
            .min_severity()
            .is_none()
        {
            return Vec::new();
        }
        let mut files = std::collections::BTreeSet::new();
        for (_, _, diff, ..) in diffs {
            files.extend(crate::related_preexisting::PatchFiles::from_diff(diff).surviving);
        }
        let files: Vec<String> = files.into_iter().collect();
        let own: std::collections::HashSet<&str> =
            diffs.iter().map(|(.., msg_id)| msg_id.as_str()).collect();
        match ctx.db.preexisting_disclosures_in_files(&files).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|d| d.disclosed_at.is_some() || !own.contains(d.patch_message_id.as_str()))
                .filter_map(|d| serde_json::from_str(&d.bug_key_json).ok())
                .collect(),
            Err(e) => {
                warn!("Failed to load recorded related pre-existing bugs: {}", e);
                Vec::new()
            }
        }
    }

    /// Verified open canonical bugs from the database in the files `diffs`
    /// touch, excluding bugs already disclosed or reserved by another patch.
    async fn candidate_related_bugs(
        ctx: &ReviewContext,
        diffs: &[(i64, i64, String, String, String, i64, String)],
    ) -> Vec<Value> {
        if ctx
            .worker_overrides
            .related_preexisting
            .min_severity()
            .is_none()
        {
            return Vec::new();
        }
        let mut files = std::collections::BTreeSet::new();
        for (_, _, diff, ..) in diffs {
            files.extend(crate::related_preexisting::PatchFiles::from_diff(diff).surviving);
        }
        let files: Vec<String> = files.into_iter().collect();
        let own: std::collections::HashSet<&str> =
            diffs.iter().map(|(.., msg_id)| msg_id.as_str()).collect();
        let disclosed_bug_ids = ctx
            .db
            .live_disclosed_bug_ids_excluding(&own)
            .await
            .unwrap_or_default();
        match ctx.db.open_bugs_in_files(&files).await {
            Ok(bugs) => bugs
                .into_iter()
                .filter(|b| {
                    b.get("bug_id")
                        .and_then(Value::as_i64)
                        .is_none_or(|id| !disclosed_bug_ids.contains(&id))
                })
                .collect(),
            Err(e) => {
                warn!("Failed to load open candidate bugs for review: {}", e);
                Vec::new()
            }
        }
    }

    /// Decides whether the review of `patchset` reports related pre-existing
    /// bugs. Any failure to read what the decision needs leaves the feature
    /// off for this patchset rather than guessing.
    async fn related_preexisting_gate(
        ctx: &ReviewContext,
        patchset: &PatchsetRow,
    ) -> crate::related_preexisting::RelatedPreexistingMode {
        use crate::related_preexisting::{GateInputs, RelatedPreexistingMode, evaluate_gate};

        let patchset_id = patchset.id;
        let info = match ctx.db.get_patchset_gate_info(patchset_id).await {
            Ok(Some(info)) => info,
            Ok(None) => return RelatedPreexistingMode::Disabled,
            Err(e) => {
                warn!(
                    "Related pre-existing bugs off for patchset {}: reading it failed: {}",
                    patchset_id, e
                );
                return RelatedPreexistingMode::Disabled;
            }
        };
        let predecessor_titles = match ctx.db.get_patchset_predecessor_titles(patchset_id).await {
            Ok(titles) => titles,
            Err(e) => {
                warn!(
                    "Related pre-existing bugs off for patchset {}: reading its lineage failed: {}",
                    patchset_id, e
                );
                return RelatedPreexistingMode::Disabled;
            }
        };
        let policy = match EmailPolicyConfig::load_async(&ctx.settings.review.email_policy_path)
            .await
        {
            Ok(policy) => policy,
            Err(e) => {
                warn!(
                    "Related pre-existing bugs off for patchset {}: loading the email policy failed: {}",
                    patchset_id, e
                );
                return RelatedPreexistingMode::Disabled;
            }
        };
        let recipients: Vec<String> = [&info.to_recipients, &info.cc_recipients]
            .into_iter()
            .flat_map(|list| crate::patch::split_address_list(list.as_deref().unwrap_or_default()))
            .collect();
        let inputs = GateInputs {
            project: ctx.settings.project.kind.unwrap_or_default(),
            subject: patchset.subject.as_deref().unwrap_or_default(),
            mr_title: patchset.mr_title.as_deref(),
            effective_version: info.effective_version,
            predecessor_titles: &predecessor_titles,
            recipients: &recipients,
        };
        match evaluate_gate(&inputs, &policy) {
            Ok(min_severity) => {
                debug!(
                    "Related pre-existing bugs on for patchset {} (min severity {})",
                    patchset_id, min_severity
                );
                RelatedPreexistingMode::Enabled { min_severity }
            }
            Err(reason) => {
                debug!(
                    "Related pre-existing bugs off for patchset {}: {:?}",
                    patchset_id, reason
                );
                RelatedPreexistingMode::Disabled
            }
        }
    }

    /// Reviews queued patches until the queue is empty or the run is
    /// cancelled, and returns one line per patch that did not get a review.
    ///
    /// The main loop and every extra worker drain the same queue, so they
    /// share this loop.
    #[allow(clippy::too_many_arguments)]
    async fn drain_review_queue(
        ctx: &ReviewContext,
        queue: &tokio::sync::Mutex<Vec<ValidJob>>,
        aborted: &std::sync::atomic::AtomicBool,
        patchset_id: i64,
        baseline_ref: &str,
        baseline_id: Option<i64>,
        input_payload: &Value,
        prompts_hash: Option<&str>,
        worktree_path: &Path,
        embargo_until: Option<i64>,
    ) -> Vec<(Option<i64>, String)> {
        let mut failures = Vec::new();
        loop {
            let Some(job) = queue.lock().await.pop() else {
                break;
            };
            match Self::check_patchset_claim_active_with_retry(&ctx.db, patchset_id).await {
                Ok(true) => {}
                Ok(false) => {
                    aborted.store(true, std::sync::atomic::Ordering::SeqCst);
                    queue.lock().await.clear();
                    break;
                }
                Err(e) => {
                    error!(
                        "Failed to verify active claim before reviewing patch {}/{}: {}",
                        patchset_id, job.index, e
                    );
                    failures.push((
                        Some(job.index),
                        format!("patch {}: claim check failed: {e:#}", job.index),
                    ));
                    let skipped: Vec<ValidJob> = queue.lock().await.drain(..).collect();
                    failures.extend(skipped.iter().rev().map(|j| {
                        (
                            Some(j.index),
                            format!("patch {}: not reviewed after a failed claim check", j.index),
                        )
                    }));
                    break;
                }
            }
            match Self::process_patch_review_contained(
                ctx,
                patchset_id,
                job.patch_id,
                job.index,
                baseline_ref,
                baseline_id,
                input_payload,
                job.commit_sha,
                prompts_hash,
                Some(worktree_path),
                &job.diff,
                embargo_until,
            )
            .await
            {
                Ok(PatchResult::Success) => {}
                Ok(PatchResult::Cancelled) => {
                    aborted.store(true, std::sync::atomic::Ordering::SeqCst);
                    queue.lock().await.clear();
                    break;
                }
                Ok(PatchResult::ReviewFailed) => failures.push((
                    Some(job.index),
                    format!("patch {}: review failed, see its review log", job.index),
                )),
                Err(e) => {
                    error!(
                        "Failed to process review for patch {}/{}: {}",
                        patchset_id, job.index, e
                    );
                    failures.push((Some(job.index), format!("patch {}: {e:#}", job.index)));
                }
            }
        }
        failures
    }

    /// Runs one patch review and turns a panic into a failure of that patch.
    ///
    /// The worker loops review queued patches one after another, and the
    /// main loop runs inside the supervised patchset task. An uncontained
    /// panic therefore abandons every patch queued behind it, and the
    /// supervisor then fails review rows that detached workers are still
    /// processing, with no reason recorded beyond "terminated abnormally".
    #[allow(clippy::too_many_arguments)]
    async fn process_patch_review_contained(
        ctx: &ReviewContext,
        patchset_id: i64,
        patch_id: i64,
        index: i64,
        baseline_ref: &str,
        baseline_id: Option<i64>,
        input_payload: &Value,
        commit_sha: Option<String>,
        prompts_hash: Option<&str>,
        worktree_path: Option<&Path>,
        diff: &str,
        embargo_until: Option<i64>,
    ) -> Result<PatchResult> {
        let review = Self::process_patch_review_inner(
            ctx,
            patchset_id,
            patch_id,
            index,
            baseline_ref,
            baseline_id,
            input_payload,
            commit_sha,
            prompts_hash,
            worktree_path,
            diff,
            embargo_until,
        );
        Self::contain_patch_panic(&ctx.db, patchset_id, patch_id, index, review).await
    }

    /// Awaits `review`; if it panics, settles the patch's review row and
    /// returns the panic message as an error instead of unwinding into the
    /// caller.
    async fn contain_patch_panic<F>(
        db: &Database,
        patchset_id: i64,
        patch_id: i64,
        index: i64,
        review: F,
    ) -> Result<PatchResult>
    where
        F: std::future::Future<Output = Result<PatchResult>>,
    {
        let review = std::panic::AssertUnwindSafe(review);
        let payload = match futures_util::FutureExt::catch_unwind(review).await {
            Ok(result) => return result,
            Err(payload) => payload,
        };
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "non-string panic payload".to_string());
        drop(payload);
        error!(
            "Review of patch {}/{} (ID: {}) panicked: {}",
            patchset_id, index, patch_id, message
        );
        let reason = truncate_failed_reason(&format!("Review task panicked: {message}"));
        match db
            .settle_panicked_patch_review(patchset_id, patch_id, &reason)
            .await
        {
            Ok(crate::db::PanickedPatchOutcome::Superseded) => {
                debug!(
                    "Patchset {} was cancelled or superseded before panicked patch {} was settled",
                    patchset_id, index
                );
                return Ok(PatchResult::Cancelled);
            }
            Ok(outcome) => info!(
                "Settled panicked patch {}/{}: {:?}",
                patchset_id, index, outcome
            ),
            Err(e) => warn!(
                "Failed to settle panicked patch {}/{}: {}",
                patchset_id, index, e
            ),
        }
        Err(anyhow::anyhow!(
            "Review of patch {}/{} (ID: {}) panicked: {}",
            patchset_id,
            index,
            patch_id,
            message
        ))
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn process_patch_review(
        ctx: &ReviewContext,
        patchset_id: i64,
        patch_id: i64,
        index: i64,
        baseline_ref: &str,
        baseline_id: Option<i64>,
        input_payload: &Value,
        commit_sha: Option<String>,
        prompts_hash: Option<&str>,
        worktree_path: Option<&Path>,
        diff: &str,
        embargo_until: Option<i64>,
    ) -> Result<PatchResult> {
        Self::process_patch_review_inner(
            ctx,
            patchset_id,
            patch_id,
            index,
            baseline_ref,
            baseline_id,
            input_payload,
            commit_sha,
            prompts_hash,
            worktree_path,
            diff,
            embargo_until,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_patch_review_inner(
        ctx: &ReviewContext,
        patchset_id: i64,
        patch_id: i64,
        index: i64,
        baseline_ref: &str,
        baseline_id: Option<i64>,
        input_payload: &Value,
        commit_sha: Option<String>,
        prompts_hash: Option<&str>,
        worktree_path: Option<&Path>,
        diff: &str,
        embargo_until: Option<i64>,
    ) -> Result<PatchResult> {
        debug!(
            "Reviewing patch {}/{} (ID: {})",
            patchset_id, index, patch_id
        );

        let successful_count = ctx
            .db
            .count_successful_reviews(patchset_id, patch_id, baseline_id)
            .await?;

        if successful_count >= ctx.target_review_count {
            debug!(
                "Patch {}/{} (ID: {}) already has {} successful reviews with baseline {:?} (target: {}). Skipping.",
                patchset_id,
                index,
                patch_id,
                successful_count,
                baseline_id,
                ctx.target_review_count
            );
            // A previous attempt may have completed the review and then failed
            // while queueing notifications or recording the patch status;
            // finish both idempotently so the outbox entries and patch status
            // cannot stay missing behind a finished review.
            let completed = ctx
                .db
                .get_latest_completed_review_for_patch(patchset_id, patch_id)
                .await?;
            // Embargoed patchsets always queue notifications once on release
            // (even if embargo_until already elapsed during review), and a
            // patch that already recorded an email_outbox row on an earlier
            // attempt must not re-run queueing after unstamped preexisting
            // reservations were released.
            let effective_embargo =
                Self::resolve_effective_embargo_until(&ctx.db, patchset_id, embargo_until).await?;
            if effective_embargo.is_none()
                && let Some(review) = completed.as_ref()
                && review.has_inline_review
                && !ctx.db.has_active_email_outbox_for_patch(patch_id).await?
            {
                let patch_msg_id = input_payload["patches"]
                    .as_array()
                    .and_then(|arr| arr.iter().find(|p| p["index"] == index))
                    .and_then(|p| p["message_id"].as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&review.patch_message_id);
                let patchset_msg_id = input_payload["message_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(patch_msg_id);
                let is_multi_patch = input_payload["patches"]
                    .as_array()
                    .is_some_and(|arr| arr.len() > 1);
                Self::queue_notifications_with_retry(
                    ctx,
                    patchset_id,
                    Some(review.id),
                    patch_id,
                    patch_msg_id,
                    patchset_msg_id,
                    index,
                    &review.inline_review,
                    Some(&review.findings),
                    &review.summary,
                    is_multi_patch,
                )
                .await?;
            }
            // A patch whose only finished pass inherited a clean verdict has
            // no Reviewed row, and stays Skipped.
            if completed.is_none() {
                Self::queue_inherited_check_unless_embargoed(
                    ctx,
                    patchset_id,
                    input_payload,
                    index,
                    effective_embargo,
                )
                .await?;
            }
            let status = if completed.is_some() {
                "Reviewed"
            } else {
                "Skipped"
            };
            ctx.db.update_patch_status(patch_id, status).await?;
            return Ok(PatchResult::Success);
        }

        if ctx
            .db
            .has_failed_review(patchset_id, patch_id, baseline_id)
            .await?
        {
            debug!(
                "Patch {}/{} (ID: {}) already has a failed review. Skipping to keep it visible.",
                patchset_id, index, patch_id
            );
            ctx.db.update_patch_status(patch_id, "Failed").await?;
            return Ok(PatchResult::ReviewFailed);
        }

        if Self::touches_only_ignored_files(diff, &ctx.settings.review.ignore_files) {
            debug!(
                "Skipping review for patch {}/{} (ID: {}) as it touches only ignored files.",
                patchset_id, index, patch_id
            );

            let review_id = match ctx
                .db
                .claim_or_create_in_review(
                    patchset_id,
                    Some(patch_id),
                    &ctx.settings.ai.provider,
                    &ctx.settings.ai.model,
                    baseline_id,
                    prompts_hash,
                )
                .await
            {
                Ok(id) => id,
                Err(e) if Self::is_deleted_review_error(&e) => {
                    debug!(
                        "Patchset {} was cancelled before skipping patch {}/{}, aborting worker",
                        patchset_id, patchset_id, index
                    );
                    return Ok(PatchResult::Cancelled);
                }
                Err(e) => return Err(e),
            };

            if let Err(e) = Self::complete_review_with_retry(
                ctx,
                review_id,
                ReviewStatus::Skipped.as_str(),
                "Skipped: touches only ignored files",
                None,
                None,
                None,
                None,
                None,
            )
            .await
            {
                if Self::is_deleted_review_error(&e) {
                    debug!(
                        "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                        review_id, patchset_id, index
                    );
                    return Ok(PatchResult::Cancelled);
                }
                // Propagate a failed review completion before the patch row is
                // moved to a terminal status, so a database error leaves both the
                // review and the patch where a retry or rerun picks them up again.
                return Err(e);
            }
            ctx.db.update_patch_status(patch_id, "Skipped").await?;
            crate::metrics::inc_review_completed(crate::metrics::ReviewOutcomeMetric::SkippedOther);

            return Ok(PatchResult::Success);
        }

        if Self::may_inherit_clean_verdict(ctx, input_payload, index)
            && let Some(prior) = Self::find_inherited_clean_review(
                ctx,
                patchset_id,
                index,
                patch_id,
                diff,
                baseline_ref,
                prompts_hash,
            )
            .await?
        {
            info!(
                "Skipping review for patch {}/{} (ID: {}): unchanged since review {} of patchset {} part {} found no issues",
                patchset_id, index, patch_id, prior.review_id, prior.patchset_id, prior.part_index
            );
            let review_id = match ctx
                .db
                .claim_or_create_in_review(
                    patchset_id,
                    Some(patch_id),
                    &ctx.settings.ai.provider,
                    &ctx.settings.ai.model,
                    baseline_id,
                    prompts_hash,
                )
                .await
            {
                Ok(id) => id,
                Err(e) if Self::is_deleted_review_error(&e) => {
                    info!(
                        "Patchset {} was cancelled before skipping patch {}/{}, aborting worker",
                        patchset_id, patchset_id, index
                    );
                    return Ok(PatchResult::Cancelled);
                }
                Err(e) => return Err(e),
            };
            // Provenance goes in while the row is still In Review, so a
            // failure here leaves a row the orphan cleanup recognizes
            // rather than a Skipped row with no source.
            ctx.db
                .set_review_inherited_from(review_id, prior.review_id)
                .await?;
            ctx.db
                .set_review_baseline_commit(review_id, baseline_ref)
                .await?;
            let result = format!(
                "Skipped: unchanged since review {} of \"{}\" (patch {}) found no issues",
                prior.review_id, prior.patchset_subject, prior.part_index
            );
            if let Err(e) = Self::complete_review_with_retry(
                ctx,
                review_id,
                ReviewStatus::Skipped.as_str(),
                &result,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            {
                if Self::is_deleted_review_error(&e) {
                    info!(
                        "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                        review_id, patchset_id, index
                    );
                    return Ok(PatchResult::Cancelled);
                }
                return Err(e);
            }
            // Queued before the patch reaches a terminal status, as a model
            // review's notifications are, so a failure leaves the patch
            // where a retry finds the finished row and queues the check.
            let effective_embargo =
                Self::resolve_effective_embargo_until(&ctx.db, patchset_id, embargo_until).await?;
            Self::queue_inherited_check_unless_embargoed(
                ctx,
                patchset_id,
                input_payload,
                index,
                effective_embargo,
            )
            .await?;
            ctx.db.update_patch_status(patch_id, "Skipped").await?;
            crate::metrics::inc_reviews_skipped_unchanged();
            let _ = ctx
                .db
                .record_completed_review_telemetry(
                    review_id,
                    patchset_id,
                    &ctx.settings.ai.provider,
                    &ctx.settings.ai.model,
                    ReviewStatus::Skipped.as_str(),
                    true,
                    0,
                    0,
                    0,
                    None,
                )
                .await;

            return Ok(PatchResult::Success);
        }

        let mut retries = 0;
        let max_retries = ctx.settings.review.max_retries;

        let mut existing_pending_review_id: Option<i64> = None;

        loop {
            match Self::check_patchset_claim_active_with_retry(&ctx.db, patchset_id).await {
                Ok(true) => {}
                Ok(false) => {
                    debug!(
                        "Patchset {} was cancelled or superseded before reviewing patch {}/{}",
                        patchset_id, patchset_id, index
                    );
                    let cancel_reason = "Cancelled because patchset was superseded or cancelled";
                    let cancel_res = match existing_pending_review_id.take() {
                        Some(id) => ctx.db.cancel_aborted_review(id, cancel_reason).await,
                        None => {
                            ctx.db
                                .cancel_pending_review_for_patch(
                                    patchset_id,
                                    Some(patch_id),
                                    cancel_reason,
                                )
                                .await
                        }
                    };
                    if let Err(e) = cancel_res {
                        warn!(
                            "Failed to cancel pending/aborted review for patchset {} patch {}: {}",
                            patchset_id, index, e
                        );
                    }
                    if let Err(e) = ctx
                        .db
                        .update_patch_status(patch_id, ReviewStatus::Cancelled.as_str())
                        .await
                    {
                        warn!(
                            "Failed to mark patch {} as Cancelled for patchset {}: {}",
                            patch_id, patchset_id, e
                        );
                    }
                    return Ok(PatchResult::Cancelled);
                }
                Err(e) => {
                    return Err(e.context(format!(
                        "failed to verify active patchset claim before reviewing patch {}/{}",
                        patchset_id, index
                    )));
                }
            }

            // In-process retries reuse existing_pending_review_id and clear
            // partial artifacts via clear_aborted_review_artifacts. Abnormal
            // task termination fails orphaned 'In Review' rows via
            // Database::fail_orphaned_in_review_rows, while
            // Database::reset_reviewing_status resets interrupted 'In Review'
            // rows to 'Pending' on daemon startup so claim_or_create_in_review
            // can reclaim them without ever sharing an active review ID across
            // two concurrent workers.
            let review_id = if let Some(id) = existing_pending_review_id.take() {
                if let Err(e) = ctx.db.clear_aborted_review_artifacts(id).await {
                    if Self::is_deleted_review_error(&e) {
                        debug!(
                            "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                            id, patchset_id, index
                        );
                        return Ok(PatchResult::Cancelled);
                    }
                    return Err(e);
                }
                id
            } else {
                match ctx
                    .db
                    .claim_or_create_in_review(
                        patchset_id,
                        Some(patch_id),
                        &ctx.settings.ai.provider,
                        &ctx.settings.ai.model,
                        baseline_id,
                        prompts_hash,
                    )
                    .await
                {
                    Ok(id) => id,
                    Err(e) if Self::is_deleted_review_error(&e) => {
                        debug!(
                            "Patchset {} was cancelled before claiming review for patch {}/{}, aborting worker",
                            patchset_id, patchset_id, index
                        );
                        return Ok(PatchResult::Cancelled);
                    }
                    Err(e) => return Err(e),
                }
            };

            // Claiming the row left its coverage columns at a full non-TLA
            // review, so only a cheap, stage-limited, or TLA-covered run has
            // anything to write. That write is not best effort: a narrowed run
            // that failed to record itself would later lend its clean verdict
            // to a full one, so the run does not start until the row says what
            // it is.
            let coverage = Self::review_coverage(&ctx.settings, diff).await;
            if coverage != crate::db::ReviewCoverage::default() {
                ctx.db.set_review_coverage(review_id, &coverage).await?;
            }

            // Recorded so a later review of the same diff can tell whether
            // it ran on the same tree. Best effort: the review itself does
            // not depend on it.
            if let Err(e) = ctx
                .db
                .set_review_baseline_commit(review_id, baseline_ref)
                .await
            {
                warn!(
                    "Failed to record baseline commit for review {} of patch {}/{}: {}",
                    review_id, patchset_id, index, e
                );
            }

            // Enter active_workers before checking worker_stopping so
            // Reviewer::shutdown() (which cancels worker_stopping before
            // calling wait_idle) cannot race past a newly starting worker.
            let worker_guard = ctx.shutdown.active_workers.enter();
            if ctx.shutdown.worker_stopping.is_cancelled() {
                drop(worker_guard);
                ctx.shutdown.stopping.cancelled().await;
                return Ok(PatchResult::Cancelled);
            }
            let result = run_review_tool(
                patchset_id,
                input_payload,
                &ctx.settings,
                ctx.db.clone(),
                baseline_ref,
                Some(index),
                commit_sha.clone(),
                ctx.quota_manager.clone(),
                review_id,
                worktree_path,
                ctx.provider.clone(),
                ctx.llm_semaphore.clone(),
                &ctx.worker_overrides,
                ctx.shutdown.worker_stopping.clone(),
            )
            .await;
            drop(worker_guard);
            if ctx.shutdown.worker_stopping.is_cancelled()
                || matches!(&result, Err(e) if e.downcast_ref::<WorkerShuttingDown>().is_some())
            {
                // Leave the review row In Review so it remains resumable; wait
                // for Reviewer::shutdown() to cancel stopping rather than
                // recording a failure or cancellation.
                ctx.shutdown.stopping.cancelled().await;
                return Ok(PatchResult::Cancelled);
            }

            match Self::check_patchset_claim_active_with_retry(&ctx.db, patchset_id).await {
                Ok(true) => {}
                Ok(false) => {
                    debug!(
                        "Patchset {} was cancelled or superseded while reviewing patch {}/{}",
                        patchset_id, patchset_id, index
                    );
                    if let Err(e) = ctx
                        .db
                        .cancel_aborted_review(
                            review_id,
                            "Cancelled because patchset was superseded or cancelled",
                        )
                        .await
                    {
                        warn!(
                            "Failed to cancel aborted review {} for patchset {} patch {}: {}",
                            review_id, patchset_id, index, e
                        );
                    }
                    if let Err(e) = ctx
                        .db
                        .update_patch_status(patch_id, ReviewStatus::Cancelled.as_str())
                        .await
                    {
                        warn!(
                            "Failed to mark patch {} as Cancelled for patchset {}: {}",
                            patch_id, patchset_id, e
                        );
                    }
                    return Ok(PatchResult::Cancelled);
                }
                Err(e) => {
                    warn!(
                        "Failed to verify active patchset claim after reviewing patch {}/{} (proceeding with fenced DB writes): {}",
                        patchset_id, index, e
                    );
                }
            }

            match result {
                Ok(mut json_output) => {
                    let can_retry = can_retry_worker_result(&json_output, retries, max_retries);
                    let patches_status = json_output["patches"].as_array();
                    let target_applied = patches_status
                        .and_then(|arr| arr.iter().find(|p| p["index"] == index))
                        .map(|p| p["status"] == "applied")
                        .unwrap_or(false);

                    // Reserve related pre-existing bugs before recording
                    // ai_interactions.output_raw or completing the review: a
                    // crash after completion would otherwise skip straight to
                    // the idempotent notification path and lose them, and
                    // filtering output_raw to the reserved winners keeps UI
                    // severity counts aligned with the inline review and email.
                    // A reservation of a review that never completes expires on
                    // its own.
                    let reserved_related =
                        if target_applied && json_output["error"].as_str().is_none() {
                            let top_inline = json_output
                                .get("inline_review")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            if let Some(review_content) =
                                json_output.get_mut("review").filter(|v| !v.is_null())
                            {
                                if let Some(inline_str) = top_inline.as_deref()
                                    && let Some(obj) = review_content.as_object_mut()
                                    && !obj.contains_key("review_inline")
                                {
                                    obj.insert(
                                        "review_inline".to_string(),
                                        Value::String(inline_str.to_string()),
                                    );
                                }
                                let won = if let Some(patch_msg_id) = input_payload["patches"]
                                    .as_array()
                                    .and_then(|arr| arr.iter().find(|p| p["index"] == index))
                                    .and_then(|p| p["message_id"].as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    let won = Self::reserve_related_preexisting(
                                        ctx,
                                        patchset_id,
                                        patch_msg_id,
                                        review_content,
                                    )
                                    .await;
                                    crate::related_preexisting::retain_reserved_disclosures(
                                        review_content,
                                        &won,
                                    );
                                    won
                                } else {
                                    crate::related_preexisting::retain_reserved_disclosures(
                                        review_content,
                                        &[],
                                    );
                                    Vec::new()
                                };
                                if let Some(updated_inline) = review_content
                                    .get("review_inline")
                                    .or_else(|| review_content.get("inline_review"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                {
                                    json_output["inline_review"] = Value::String(updated_inline);
                                }
                                won
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        };

                    let history = json_output.get("history");
                    let logs_str = if let Some(h) = history {
                        let mut scrubbed = h.clone();
                        crate::ai::scrub_thought_signatures(&mut scrubbed);
                        serde_json::to_string_pretty(&scrubbed).ok()
                    } else {
                        None
                    };

                    if let Some(fv) = json_output["format_violations"].as_u64() {
                        crate::metrics::add_ai_errors(
                            crate::metrics::AiErrorKind::FormatViolation,
                            fv,
                        );
                    }
                    let model_label = review_model_label(&json_output, &ctx.settings.ai.model);
                    let interaction_id = if let Some(tokens_in) = json_output["tokens_in"].as_u64()
                    {
                        let t_out = json_output["tokens_out"].as_u64().unwrap_or(0);
                        let t_cached = json_output["tokens_cached"].as_u64().unwrap_or(0);
                        crate::metrics::add_ai_tokens(
                            crate::metrics::AiWorkload::Review,
                            tokens_in.saturating_sub(t_cached),
                            t_cached,
                            t_out,
                        );
                        let i_id = generate_interaction_id();
                        let input_ctx = json_output["input_context"].as_str().unwrap_or("");
                        let output_raw = if let Some(r) = json_output.get("review") {
                            r.to_string()
                        } else if let Some(e) = json_output.get("error") {
                            e.to_string()
                        } else {
                            String::new()
                        };

                        match ctx
                            .db
                            .create_ai_interaction(AiInteractionParams {
                                id: &i_id,
                                parent_id: None,
                                workflow_id: None,
                                provider: &ctx.settings.ai.provider,
                                model: &model_label,
                                input: input_ctx,
                                output: &output_raw,
                                tokens_in: tokens_in as u32,
                                tokens_out: json_output["tokens_out"].as_u64().unwrap_or(0) as u32,
                                tokens_cached: json_output["tokens_cached"].as_u64().unwrap_or(0)
                                    as u32,
                            })
                            .await
                        {
                            Ok(()) => Some(i_id),
                            Err(e) => {
                                warn!("Failed to record AI interaction {}: {}", i_id, e);
                                None
                            }
                        }
                    } else {
                        None
                    };

                    if target_applied {
                        if let Some(error_msg) = json_output["error"].as_str() {
                            error!(
                                "Review tool returned error for ps={} idx={}: {}",
                                patchset_id, index, error_msg
                            );
                            if can_retry {
                                retries += 1;
                                // Keep the review row In Review and hand it to the next
                                // attempt so an intermediate retry never writes a Failed row
                                // that would poison has_failed_review() on crash recovery.
                                existing_pending_review_id = Some(review_id);
                                continue;
                            }
                            if let Err(e) = Self::complete_review_with_retry(
                                ctx,
                                review_id,
                                ReviewStatus::Failed.as_str(),
                                error_msg,
                                None,
                                interaction_id.as_deref(),
                                None,
                                logs_str.as_deref(),
                                Some(&model_label),
                            )
                            .await
                            {
                                if Self::is_deleted_review_error(&e) {
                                    debug!(
                                        "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                        review_id, patchset_id, index
                                    );
                                    return Ok(PatchResult::Cancelled);
                                }
                                error!("Failed to complete review {}: {}", review_id, e);
                                // Propagate a failed review completion before the patch row is
                                // moved to a terminal status, so a database error leaves both the
                                // review and the patch where a retry or rerun picks them up again.
                                return Err(e);
                            }
                            ctx.db.update_patch_status(patch_id, "Failed").await?;
                            Self::record_failed_review_metrics(
                                ctx,
                                review_id,
                                patchset_id,
                                Some(&json_output),
                            )
                            .await;
                            return Ok(PatchResult::ReviewFailed);
                        } else if let Some(review_content) = json_output.get("review") {
                            if !review_content.is_null() {
                                if let Some(findings_arr) =
                                    review_content.get("findings").and_then(|f| f.as_array())
                                {
                                    for f in findings_arr {
                                        let severity_str = f["severity"].as_str().unwrap_or("Low");
                                        let severity = Severity::from_str(severity_str);

                                        let problem =
                                            f["problem"].as_str().unwrap_or("").to_string();
                                        let severity_explanation = f["severity_explanation"]
                                            .as_str()
                                            .map(|s| s.to_string());
                                        let preexisting = f["preexisting"].as_bool();
                                        if preexisting == Some(true)
                                            && !ctx.settings.linux_bug.enabled
                                        {
                                            continue;
                                        }
                                        let locations = f.get("locations").cloned();
                                        let prior_attribution: Option<
                                            crate::prior_context::PriorAttribution,
                                        > = f
                                            .get("prior_attribution")
                                            .filter(|v| !v.is_null())
                                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                                        let found_by = f.get("found_by").and_then(|v| v.as_str());

                                        if let Err(e) = ctx
                                            .db
                                            .create_finding_with_provenance(
                                                Finding {
                                                    review_id,
                                                    severity,
                                                    severity_explanation,
                                                    problem,
                                                    preexisting,
                                                    locations,
                                                },
                                                prior_attribution.as_ref(),
                                                found_by,
                                            )
                                            .await
                                        {
                                            if Self::is_deleted_review_error(&e) {
                                                debug!(
                                                    "Review {} for patch {}/{} was deleted by a concurrent rerun while saving findings, aborting",
                                                    review_id, patchset_id, index
                                                );
                                                return Ok(PatchResult::Cancelled);
                                            }
                                            return Err(e);
                                        }
                                    }
                                }

                                if let Some(resolutions_arr) = review_content
                                    .get("prior_resolutions")
                                    .and_then(|v| v.as_array())
                                    && !resolutions_arr.is_empty()
                                    && let Err(e) = ctx
                                        .db
                                        .insert_prior_feedback_resolutions(
                                            review_id,
                                            patchset_id,
                                            Some(patch_id),
                                            resolutions_arr,
                                        )
                                        .await
                                {
                                    if Self::is_deleted_review_error(&e) {
                                        debug!(
                                            "Review {} for patch {}/{} was deleted by a concurrent rerun while saving prior resolutions, aborting",
                                            review_id, patchset_id, index
                                        );
                                        return Ok(PatchResult::Cancelled);
                                    }
                                    return Err(e);
                                }

                                let summary =
                                    review_content["summary"].as_str().unwrap_or("").to_string();
                                let result_desc = "Review completed successfully.";

                                let raw_inline_review = json_output["inline_review"].as_str();
                                let has_any_findings = review_content
                                    .get("findings")
                                    .and_then(|f| f.as_array())
                                    .is_some_and(|arr| !arr.is_empty());

                                let composed_inline_review = if !reserved_related.is_empty()
                                    || raw_inline_review.is_some_and(|s| s.contains("[BUG_REF"))
                                {
                                    let domain = if ctx.settings.project.domain.is_empty() {
                                        "sashiko.dev"
                                    } else {
                                        ctx.settings.project.domain.as_str()
                                    };
                                    let (_, body) = crate::related_preexisting::compose_inline_review_with_related(
                                        raw_inline_review.unwrap_or(""),
                                        has_any_findings,
                                        &reserved_related,
                                        domain,
                                    );
                                    Some(body)
                                } else {
                                    None
                                };
                                let inline_review =
                                    composed_inline_review.as_deref().or(raw_inline_review);

                                // Persist the Reviewed status before queueing
                                // pre-existing bug discoveries or notifications so
                                // neither bug enrichment nor an email/Patchwork worker
                                // can publish artifacts for an uncompleted review
                                // whose row might be cancelled or deleted by a rerun.
                                if let Err(e) = Self::complete_review_with_retry(
                                    ctx,
                                    review_id,
                                    ReviewStatus::Reviewed.as_str(),
                                    result_desc,
                                    Some(&summary),
                                    interaction_id.as_deref(),
                                    inline_review,
                                    logs_str.as_deref(),
                                    Some(&model_label),
                                )
                                .await
                                {
                                    if Self::is_deleted_review_error(&e) {
                                        debug!(
                                            "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                            review_id, patchset_id, index
                                        );
                                        return Ok(PatchResult::Cancelled);
                                    }
                                    return Err(e.context(format!(
                                        "Failed to save review completion for patch {}/{} (ID: {})",
                                        patchset_id, index, patch_id
                                    )));
                                }
                                crate::metrics::inc_review_completed(
                                    crate::metrics::ReviewOutcomeMetric::Reviewed,
                                );
                                let t_in = json_output["tokens_in"].as_u64().unwrap_or(0);
                                let t_out = json_output["tokens_out"].as_u64().unwrap_or(0);
                                let t_cached = json_output["tokens_cached"].as_u64().unwrap_or(0);
                                if let Ok(dur_secs) = ctx
                                    .db
                                    .record_completed_review_telemetry(
                                        review_id,
                                        patchset_id,
                                        &ctx.settings.ai.provider,
                                        &model_label,
                                        ReviewStatus::Reviewed.as_str(),
                                        false,
                                        t_in as i64,
                                        t_out as i64,
                                        t_cached as i64,
                                        Some(review_content),
                                    )
                                    .await
                                {
                                    crate::metrics::observe_review_duration(
                                        std::time::Duration::from_secs(dur_secs),
                                    );
                                }

                                if ctx.settings.linux_bug.enabled
                                    && let Some(arr) =
                                        review_content.get("concerns").and_then(|f| f.as_array())
                                {
                                    for concern in arr {
                                        let problem = concern
                                            .get("description")
                                            .or_else(|| concern.get("type"))
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        if problem.is_empty() {
                                            continue;
                                        }
                                        let reasoning = concern
                                            .get("reasoning")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        let locations = concern.get("locations").cloned();
                                        let mut source_files = Vec::new();
                                        if let Some(locs) =
                                            locations.as_ref().and_then(|v| v.as_array())
                                        {
                                            for loc in locs {
                                                if let Some(f) =
                                                    loc.get("file").and_then(|v| v.as_str())
                                                {
                                                    source_files.push(f.to_string());
                                                }
                                            }
                                        }
                                        let project = ctx.settings.project.kind.unwrap_or_default();
                                        let mindex = crate::maintainers::get_global_maintainers()
                                            .unwrap_or_else(|| {
                                                crate::maintainers::MaintainersIndex::load_for_project(
                                                    project,
                                                    std::path::Path::new(
                                                        &ctx.settings.git.repository_path,
                                                    ),
                                                )
                                            });
                                        let matched_subsystems: Vec<_> = if project
                                            .uses_maintainers()
                                        {
                                            if mindex.is_ready_for_reconcile() {
                                                mindex.attribute_files(&source_files)
                                            } else {
                                                Vec::new()
                                            }
                                        } else {
                                            let mut subs: Vec<_> =
                                                crate::workflows::linux_bug::extract_directory_subsystems_for_project(
                                                    &source_files,
                                                    project,
                                                )
                                                .into_iter()
                                                .map(
                                                    crate::db::AttributedSubsystem::from_path_prefix,
                                                )
                                                .collect();
                                            subs.extend(
                                                mindex
                                                    .bugs_access_sections(&source_files)
                                                    .into_iter()
                                                    .map(crate::db::AttributedSubsystem::from_upstream_grant),
                                            );
                                            subs
                                        };

                                        let input = crate::api::BugInput {
                                            problem,
                                            reasoning,
                                            locations,
                                            subsystems: matched_subsystems,
                                            source_files,
                                            commit_sha: commit_sha.clone(),
                                            patchset_id: Some(patchset_id),
                                            patch_id: Some(patch_id),
                                            baseline_sha: Some(baseline_ref.to_string()),
                                            review_id: Some(review_id),
                                            min_severity: None,
                                        };
                                        let repo_path = std::path::PathBuf::from(
                                            &ctx.settings.git.repository_path,
                                        );
                                        let mainline_sha =
                                            crate::workflows::linux_bug::resolve_mainline_sha(
                                                &repo_path, project,
                                            )
                                            .await;

                                        let mut toolbox = None;
                                        let base_path = if repo_path.exists() {
                                            Some(repo_path.clone())
                                        } else {
                                            worktree_path.map(|wt| wt.to_path_buf())
                                        };
                                        if let Some(target_dir) = base_path {
                                            let mut tb = crate::toolbox::ToolBox::new(target_dir);
                                            if let Some(m_sha) = mainline_sha {
                                                tb.set_virtual_head(m_sha);
                                            }
                                            toolbox = Some(Arc::new(tb));
                                        }
                                        let review_tool = match project {
                                            crate::project::ProjectId::Linux => {
                                                "sashiko:linux_patch_review"
                                            }
                                            crate::project::ProjectId::Sashiko => {
                                                "sashiko:sashiko_patch_review"
                                            }
                                            crate::project::ProjectId::Gcc => {
                                                "sashiko:gcc_patch_review"
                                            }
                                            crate::project::ProjectId::Qemu => {
                                                "sashiko:qemu_patch_review"
                                            }
                                            crate::project::ProjectId::Zephyr => {
                                                "sashiko:zephyr_patch_review"
                                            }
                                            crate::project::ProjectId::E2fsprogs => {
                                                "sashiko:e2fsprogs_patch_review"
                                            }
                                            crate::project::ProjectId::Llvm => {
                                                "sashiko:llvm_patch_review"
                                            }
                                            crate::project::ProjectId::BinutilsGdb => {
                                                "sashiko:binutils_gdb_patch_review"
                                            }
                                            crate::project::ProjectId::Openjdk => {
                                                "sashiko:openjdk_patch_review"
                                            }
                                            crate::project::ProjectId::Cpython => {
                                                "sashiko:cpython_patch_review"
                                            }
                                        };
                                        let discovery_db = ctx.db.with_bug_actor(
                                            ctx.settings.project.attribution(),
                                            review_tool,
                                            Some(model_label.clone()),
                                        );
                                        if let Err(e) =
                                            crate::workflows::linux_bug::process_issue_for_project(
                                                ctx.provider.as_ref(),
                                                toolbox,
                                                &discovery_db,
                                                input,
                                                Some("bug"),
                                                project,
                                            )
                                            .await
                                        {
                                            warn!(
                                                "Failed to queue candidate pre-existing bug: {}",
                                                e
                                            );
                                        }
                                    }
                                }

                                if let Some(inline) = inline_review {
                                    // Any patchset carrying embargo_until defers notifications to
                                    // release_patchset_results / queue_patchset_notifications so
                                    // an embargo that elapses mid-review never queues twice.
                                    let effective_embargo = Self::resolve_effective_embargo_until(
                                        &ctx.db,
                                        patchset_id,
                                        embargo_until,
                                    )
                                    .await?;
                                    if let Some(until) = effective_embargo {
                                        debug!(
                                            "Review completed under embargo (until {}) for patch {}/{}",
                                            until, patchset_id, index
                                        );
                                    } else {
                                        let patch_msg_id = input_payload["patches"]
                                            .as_array()
                                            .and_then(|arr| {
                                                arr.iter().find(|p| p["index"] == index)
                                            })
                                            .and_then(|p| p["message_id"].as_str())
                                            .unwrap_or("");

                                        let patchset_msg_id = input_payload["message_id"]
                                            .as_str()
                                            .unwrap_or(patch_msg_id);
                                        let is_multi_patch = input_payload["patches"]
                                            .as_array()
                                            .is_some_and(|arr| arr.len() > 1);

                                        Self::queue_notifications_with_retry(
                                            ctx,
                                            patchset_id,
                                            Some(review_id),
                                            patch_id,
                                            patch_msg_id,
                                            patchset_msg_id,
                                            index,
                                            inline,
                                            review_content["findings"].as_array(),
                                            &summary,
                                            is_multi_patch,
                                        )
                                        .await?;
                                    }
                                }
                                ctx.db.update_patch_status(patch_id, "Reviewed").await?;
                                return Ok(PatchResult::Success);
                            } else if ctx.settings.ai.no_ai {
                                debug!(
                                    "Review skipped as requested for ps={} idx={}",
                                    patchset_id, index
                                );
                                if let Err(e) = Self::complete_review_with_retry(
                                    ctx,
                                    review_id,
                                    ReviewStatus::Skipped.as_str(),
                                    "Skipped AI review via --no-ai",
                                    None,
                                    interaction_id.as_deref(),
                                    None,
                                    logs_str.as_deref(),
                                    Some(&model_label),
                                )
                                .await
                                {
                                    if Self::is_deleted_review_error(&e) {
                                        debug!(
                                            "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                            review_id, patchset_id, index
                                        );
                                        return Ok(PatchResult::Cancelled);
                                    }
                                    error!("Failed to complete review {}: {}", review_id, e);
                                    // Propagate a failed review completion before the patch row is
                                    // moved to a terminal status, so a database error leaves both the
                                    // review and the patch where a retry or rerun picks them up again.
                                    return Err(e);
                                }
                                ctx.db.update_patch_status(patch_id, "Skipped").await?;
                                crate::metrics::inc_review_completed(
                                    crate::metrics::ReviewOutcomeMetric::SkippedOther,
                                );
                                return Ok(PatchResult::Success);
                            } else {
                                if can_retry {
                                    retries += 1;
                                    // Keep the review row In Review and hand it to the next
                                    // attempt so an intermediate retry never writes a Failed row
                                    // that would poison has_failed_review() on crash recovery.
                                    existing_pending_review_id = Some(review_id);
                                    continue;
                                }
                                if let Err(e) = Self::complete_review_with_retry(
                                    ctx,
                                    review_id,
                                    ReviewStatus::Failed.as_str(),
                                    "AI returned null response",
                                    None,
                                    interaction_id.as_deref(),
                                    None,
                                    logs_str.as_deref(),
                                    Some(&model_label),
                                )
                                .await
                                {
                                    if Self::is_deleted_review_error(&e) {
                                        debug!(
                                            "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                            review_id, patchset_id, index
                                        );
                                        return Ok(PatchResult::Cancelled);
                                    }
                                    error!("Failed to complete review {}: {}", review_id, e);
                                    // Propagate a failed review completion before the patch row is
                                    // moved to a terminal status, so a database error leaves both the
                                    // review and the patch where a retry or rerun picks them up again.
                                    return Err(e);
                                }
                                ctx.db.update_patch_status(patch_id, "Failed").await?;
                                Self::record_failed_review_metrics(
                                    ctx,
                                    review_id,
                                    patchset_id,
                                    Some(&json_output),
                                )
                                .await;
                                return Ok(PatchResult::ReviewFailed);
                            }
                        } else {
                            let error_msg = json_output["error"]
                                .as_str()
                                .unwrap_or("Missing review content");
                            if can_retry {
                                retries += 1;
                                // Keep the review row In Review and hand it to the next
                                // attempt so an intermediate retry never writes a Failed row
                                // that would poison has_failed_review() on crash recovery.
                                existing_pending_review_id = Some(review_id);
                                continue;
                            }
                            if let Err(e) = Self::complete_review_with_retry(
                                ctx,
                                review_id,
                                ReviewStatus::Failed.as_str(),
                                error_msg,
                                None,
                                interaction_id.as_deref(),
                                None,
                                logs_str.as_deref(),
                                Some(&model_label),
                            )
                            .await
                            {
                                if Self::is_deleted_review_error(&e) {
                                    debug!(
                                        "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                        review_id, patchset_id, index
                                    );
                                    return Ok(PatchResult::Cancelled);
                                }
                                error!("Failed to complete review {}: {}", review_id, e);
                                // Propagate a failed review completion before the patch row is
                                // moved to a terminal status, so a database error leaves both the
                                // review and the patch where a retry or rerun picks them up again.
                                return Err(e);
                            }
                            ctx.db.update_patch_status(patch_id, "Failed").await?;
                            Self::record_failed_review_metrics(
                                ctx,
                                review_id,
                                patchset_id,
                                Some(&json_output),
                            )
                            .await;
                            return Ok(PatchResult::ReviewFailed);
                        }
                    } else {
                        // Tool failed to process or missing patches array
                        let error_msg = json_output["error"]
                            .as_str()
                            .unwrap_or("Tool failed to return patch status");
                        if can_retry {
                            retries += 1;
                            // Keep the review row In Review and hand it to the next
                            // attempt so an intermediate retry never writes a Failed row
                            // that would poison has_failed_review() on crash recovery.
                            existing_pending_review_id = Some(review_id);
                            continue;
                        }
                        if let Err(e) = Self::complete_review_with_retry(
                            ctx,
                            review_id,
                            ReviewStatus::Failed.as_str(),
                            error_msg,
                            None,
                            interaction_id.as_deref(),
                            None,
                            logs_str.as_deref(),
                            Some(&model_label),
                        )
                        .await
                        {
                            if Self::is_deleted_review_error(&e) {
                                debug!(
                                    "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                    review_id, patchset_id, index
                                );
                                return Ok(PatchResult::Cancelled);
                            }
                            error!("Failed to complete review {}: {}", review_id, e);
                            // Propagate a failed review completion before the patch row is
                            // moved to a terminal status, so a database error leaves both the
                            // review and the patch where a retry or rerun picks them up again.
                            return Err(e);
                        }
                        ctx.db.update_patch_status(patch_id, "Failed").await?;
                        Self::record_failed_review_metrics(
                            ctx,
                            review_id,
                            patchset_id,
                            Some(&json_output),
                        )
                        .await;
                        return Ok(PatchResult::ReviewFailed);
                    }
                }
                Err(e) => {
                    if e.downcast_ref::<ReviewError>()
                        .is_some_and(|re| matches!(re, ReviewError::Cancelled))
                    {
                        info!(
                            "Review cancelled for patchset {} patch {}",
                            patchset_id, index
                        );
                        if let Err(err) = ctx
                            .db
                            .cancel_aborted_review(
                                review_id,
                                "Cancelled because patchset was superseded or cancelled",
                            )
                            .await
                        {
                            warn!(
                                "Failed to cancel aborted review {} for patchset {} patch {}: {}",
                                review_id, patchset_id, index, err
                            );
                        }
                        if let Err(err) = ctx
                            .db
                            .update_patch_status(patch_id, ReviewStatus::Cancelled.as_str())
                            .await
                        {
                            warn!(
                                "Failed to mark patch {} as Cancelled for patchset {}: {}",
                                patch_id, patchset_id, err
                            );
                        }
                        return Ok(PatchResult::Cancelled);
                    }
                    let budget_exceeded = e
                        .downcast_ref::<ReviewError>()
                        .is_some_and(|re| matches!(re, ReviewError::BudgetExceeded(_)));
                    error!("Review execution failed for {}: {}", patchset_id, e);
                    if !budget_exceeded
                        && !crate::ai::codex_cli::is_incomplete_error(&e)
                        && retries < max_retries
                    {
                        retries += 1;
                        // Keep the review row In Review and hand it to the next
                        // attempt so an intermediate retry never writes a Failed row
                        // that would poison has_failed_review() on crash recovery.
                        existing_pending_review_id = Some(review_id);
                        continue;
                    }
                    if let Err(err) = Self::complete_review_with_retry(
                        ctx,
                        review_id,
                        ReviewStatus::Failed.as_str(),
                        &format!("Tool error: {}", e),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    {
                        if Self::is_deleted_review_error(&err) {
                            debug!(
                                "Review {} for patch {}/{} was deleted by a concurrent rerun, aborting superseded worker",
                                review_id, patchset_id, index
                            );
                            return Ok(PatchResult::Cancelled);
                        }
                        error!("Failed to complete review {}: {}", review_id, err);
                        // Propagate a failed review completion before the patch row is
                        // moved to a terminal status, so a database error leaves both the
                        // review and the patch where a retry or rerun picks them up again.
                        return Err(err);
                    }
                    ctx.db.update_patch_status(patch_id, "Failed").await?;
                    Self::record_failed_review_metrics(ctx, review_id, patchset_id, None).await;
                    return Ok(PatchResult::ReviewFailed);
                }
            }
        }
    }

    async fn record_failed_review_metrics(
        ctx: &ReviewContext,
        review_id: i64,
        patchset_id: i64,
        json_output: Option<&serde_json::Value>,
    ) {
        crate::metrics::inc_review_completed(crate::metrics::ReviewOutcomeMetric::Failed);
        let (t_in, t_out, t_cached) = json_output.map_or((0, 0, 0), |v| {
            (
                v["tokens_in"].as_u64().unwrap_or(0),
                v["tokens_out"].as_u64().unwrap_or(0),
                v["tokens_cached"].as_u64().unwrap_or(0),
            )
        });
        let model_label = json_output
            .map(|output| review_model_label(output, &ctx.settings.ai.model))
            .unwrap_or_else(|| ctx.settings.ai.model.clone());
        let _ = ctx
            .db
            .record_completed_review_telemetry(
                review_id,
                patchset_id,
                &ctx.settings.ai.provider,
                &model_label,
                ReviewStatus::Failed.as_str(),
                false,
                t_in as i64,
                t_out as i64,
                t_cached as i64,
                None,
            )
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_review_tool(
    patchset_id: i64,
    input_payload: &serde_json::Value,
    settings: &Settings,
    db: Arc<Database>,
    baseline: &str,
    review_index: Option<i64>,
    review_commit: Option<String>,
    quota_manager: Arc<QuotaManager>,
    review_id: i64,
    worktree_path: Option<&Path>,
    provider: Arc<dyn AiProvider>,
    llm_semaphore: Arc<Semaphore>,
    worker_overrides: &WorkerSubprocessOverrides,
    stopping: CancellationToken,
) -> Result<serde_json::Value> {
    let cmd = default_worker_command()?;
    run_review_tool_with_cmd_and_overrides(
        cmd,
        patchset_id,
        input_payload,
        settings,
        db,
        baseline,
        review_index,
        review_commit,
        quota_manager,
        review_id,
        worktree_path,
        provider,
        llm_semaphore,
        worker_overrides,
        stopping,
    )
    .await
}

fn default_worker_command() -> Result<Command> {
    let exe_path = std::env::current_exe()?;
    let bin_dir = exe_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let is_test_runner = bin_dir.file_name().and_then(|f| f.to_str()) == Some("deps");

    let mut c = if !is_test_runner {
        Command::new(exe_path)
    } else if let Some(parent) = bin_dir.parent()
        && parent.join("sashiko").exists()
    {
        Command::new(parent.join("sashiko"))
    } else if bin_dir.join("sashiko").exists() {
        Command::new(bin_dir.join("sashiko"))
    } else {
        warn!("Running in test runner without compiled sashiko binary, falling back to cargo run");
        let mut c = Command::new("cargo");
        c.args(["run", "--bin", "sashiko", "--"]);
        c
    };
    c.arg("worker");
    Ok(c)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_review_tool_with_cmd(
    cmd: Command,
    patchset_id: i64,
    input_payload: &serde_json::Value,
    settings: &Settings,
    db: Arc<Database>,
    baseline: &str,
    review_index: Option<i64>,
    review_commit: Option<String>,
    quota_manager: Arc<QuotaManager>,
    review_id: i64,
    worktree_path: Option<&Path>,
    provider: Arc<dyn AiProvider>,
    llm_semaphore: Arc<Semaphore>,
) -> Result<serde_json::Value> {
    run_review_tool_with_cmd_and_overrides(
        cmd,
        patchset_id,
        input_payload,
        settings,
        db,
        baseline,
        review_index,
        review_commit,
        quota_manager,
        review_id,
        worktree_path,
        provider,
        llm_semaphore,
        &WorkerSubprocessOverrides::default(),
        CancellationToken::new(),
    )
    .await
}

fn worker_ai_provider(configured: &str, agent_tools: bool) -> &'static str {
    if agent_tools {
        return "stdio-agy-acp";
    }
    match configured {
        "claude" | "stdio-claude" | "claude-cli" | "codex-cli" | "copilot-cli" | "kiro-cli"
        | "goose" | "goose-cli" => "stdio-claude",
        _ => "stdio-gemini",
    }
}

fn agent_tool_usage(
    payload: &Value,
    review_id: i64,
    settings: &Settings,
) -> Result<crate::db::ToolUsage> {
    let name = payload["name"]
        .as_str()
        .context("missing agent tool name")?;
    let arguments = payload["arguments"]
        .as_object()
        .context("missing agent tool arguments")?;
    let output_length = payload["output_length"]
        .as_u64()
        .context("missing agent tool output length")?;
    Ok(crate::db::ToolUsage {
        review_id,
        provider: settings.ai.provider.clone(),
        model: settings.ai.model.clone(),
        tool_name: name.to_owned(),
        arguments: Some(serde_json::to_string(arguments)?),
        output_length: i64::try_from(output_length)?,
    })
}

fn agent_tool_usages(
    payload: &Value,
    review_id: i64,
    settings: &Settings,
) -> Result<Vec<crate::db::ToolUsage>> {
    payload
        .as_array()
        .context("missing agent tool usage batch")?
        .iter()
        .map(|usage| agent_tool_usage(usage, review_id, settings))
        .collect()
}

async fn generate_for_worker(
    provider: &dyn AiProvider,
    request: &AiRequest,
    endpoint: Option<Value>,
    context_tag: String,
) -> Result<AiResponse> {
    let endpoint = if provider.uses_agent_tools() {
        endpoint
            .map(serde_json::from_value::<crate::ai::agent_tools::Endpoint>)
            .transpose()?
    } else {
        None
    };
    if endpoint.as_ref().is_some_and(|e| !e.is_valid()) {
        anyhow::bail!("invalid session tool bridge");
    }
    if provider.uses_agent_tools()
        && request
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        && endpoint.is_none()
    {
        anyhow::bail!("missing session tool bridge");
    }
    let generation =
        crate::ai::LOG_CONTEXT.scope(context_tag, provider.generate_content(request.clone()));
    match endpoint {
        Some(endpoint) => {
            crate::ai::agent_tools::ENDPOINT
                .scope(endpoint, generation)
                .await
        }
        None => generation.await,
    }
}

/// Configures worker CLI arguments and sanitized environment variables for a
/// review subprocess before spawning.
fn configure_worker_command(
    cmd: &mut Command,
    settings: &Settings,
    baseline: &str,
    review_index: Option<i64>,
    review_commit: Option<&str>,
    worktree_path: Option<&Path>,
    worker_overrides: &WorkerSubprocessOverrides,
) {
    // Always, in practice: the daemon is required to name one. Without the flag
    // a worker puts its worktree under the system temporary directory.
    if !settings.git.repository_path.trim().is_empty() {
        cmd.arg("--repo").arg(&settings.git.repository_path);
    }

    if let Some(dir) = settings.review.worktree_dir.as_deref() {
        cmd.arg("--worktree-dir").arg(dir);
    }

    if let Some(ref prompts) = worker_overrides.prompts {
        cmd.arg("--prompts").arg(prompts);
    }

    if worker_overrides.report_preexisting {
        cmd.arg("--report-preexisting");
    } else if let Some(min_severity) = worker_overrides.related_preexisting.min_severity() {
        cmd.arg("--related-preexisting-min-severity")
            .arg(min_severity.as_str());
    }

    cmd.args([
        "--json",
        "--baseline",
        baseline,
        // The worker is a fresh process with a cleared environment, so it
        // would otherwise fall back to the default project and load the
        // kernel prompts no matter what this daemon was started for.
        "--project",
        settings.project.kind.unwrap_or_default().as_str(),
    ]);

    cmd.env_clear();

    // Only restore critical, non-sensitive system variables
    for var in &[
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "TERM",
        "MALLOC_ARENA_MAX",
    ] {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }

    cmd.env("NO_COLOR", "1");

    // Forward SASHIKO_* env vars to the child so that env-var overrides
    // (e.g. SASHIKO_AI__MODEL, SASHIKO_GIT__REPOSITORY_PATH) are visible
    // to the review binary's config loading.
    for (key, value) in std::env::vars() {
        if key.starts_with("SASHIKO_") {
            cmd.env(&key, &value);
        }
    }

    // Override log formatting after forwarding SASHIKO_* so the worker always
    // prefixes lines with their tracing level (even when the parent daemon runs
    // with SASHIKO_LOG_PLAIN=1 in a container).
    cmd.env_remove("SASHIKO_LOG_PLAIN");
    cmd.env("SASHIKO_LOG_LEVEL_ONLY", "1");
    if let Ok(rust_log) = std::env::var("RUST_LOG") {
        cmd.env("RUST_LOG", rust_log);
    }

    if let Some(ref settings_path) = worker_overrides.settings_path {
        cmd.env("SASHIKO_CONFIG", settings_path);
    }

    if tracing::enabled!(tracing::Level::DEBUG) {
        cmd.arg("--debug");
    }

    if let Some(idx) = review_index {
        cmd.arg("--review-patch-index").arg(idx.to_string());
    }

    if let Some(commit) = review_commit {
        cmd.arg("--review-commit").arg(commit);
    }

    if settings.ai.no_ai {
        cmd.arg("--no-ai");
    }

    if let Some(path) = worktree_path {
        cmd.arg("--reuse-worktree").arg(path);
    }

    if let Some(stages) = &settings.review.stages {
        let stages_str = stages
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",");
        cmd.arg("--stages").arg(stages_str);
    }

    if settings.review.cheap {
        cmd.arg("--cheap");
    }

    if worker_overrides.ignore_file_docs {
        cmd.arg("--ignore-file-docs");
    } else if worker_overrides.trust_daemon_file_docs {
        cmd.arg("--trust-daemon-file-docs");
    }

    for doc_path in &settings.review.cli_docs {
        cmd.arg("--docs").arg(doc_path);
    }

    if let Some(effort) = settings.effective_effort() {
        cmd.arg("--effort").arg(effort.as_str());
    }
}

const WORKER_SIGTERM_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
const WORKER_SIGKILL_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
const WORKER_SHUTDOWN_DRAIN: std::time::Duration = std::time::Duration::from_millis(2500);

const _: () = {
    assert!(
        WORKER_SIGTERM_GRACE.as_millis() + WORKER_SIGKILL_WAIT.as_millis()
            <= WORKER_SHUTDOWN_DRAIN.as_millis()
    );
    assert!(
        WORKER_SHUTDOWN_DRAIN.as_millis() < crate::worker::review_jobs::SHUTDOWN_GRACE.as_millis()
    );
};

/// Sends SIGTERM first so the worker's signal handler can run
/// `shutdown_live_groups()` and remove active TLC scratch directories, then
/// escalates to a process-group SIGKILL via `worker_group` after a brief grace
/// window if it does not exit.
async fn terminate_worker_child(
    child: &mut tokio::process::Child,
    worker_group: &mut crate::ai::cli_common::GroupGuard,
) {
    if let Some(pid) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        if matches!(
            tokio::time::timeout(WORKER_SIGTERM_GRACE, child.wait()).await,
            Ok(Ok(_))
        ) {
            worker_group.disarm();
            return;
        }
    }
    worker_group.kill();
    let _ = child.start_kill();
    let _ = tokio::time::timeout(WORKER_SIGKILL_WAIT, child.wait()).await;
}

#[allow(clippy::too_many_arguments)]
async fn run_review_tool_with_cmd_and_overrides(
    mut cmd: Command,
    patchset_id: i64,
    input_payload: &serde_json::Value,
    settings: &Settings,
    db: Arc<Database>,
    baseline: &str,
    review_index: Option<i64>,
    review_commit: Option<String>,
    quota_manager: Arc<QuotaManager>,
    review_id: i64,
    worktree_path: Option<&Path>,
    provider: Arc<dyn AiProvider>,
    llm_semaphore: Arc<Semaphore>,
    worker_overrides: &WorkerSubprocessOverrides,
    stopping: CancellationToken,
) -> Result<serde_json::Value> {
    configure_worker_command(
        &mut cmd,
        settings,
        baseline,
        review_index,
        review_commit.as_deref(),
        worktree_path,
        worker_overrides,
    );
    cmd.args([
        "--ai-provider",
        worker_ai_provider(&settings.ai.provider, provider.uses_agent_tools()),
    ]);

    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let mut worker_group =
        crate::ai::cli_common::GroupGuard::new(child.id().and_then(|id| i32::try_from(id).ok()));
    #[cfg(not(unix))]
    let mut worker_group = crate::ai::cli_common::GroupGuard::new(None);

    let log_turns = settings.ai.log_turns;
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                match classify_worker_stderr_line(&line, log_turns) {
                    (WorkerStderrLevel::Error, msg) => error!("[review-bin] {}", msg),
                    (WorkerStderrLevel::Warn, msg) => warn!("[review-bin] {}", msg),
                    (WorkerStderrLevel::Info, msg) => info!("[review-bin] {}", msg),
                    (WorkerStderrLevel::StageContext, msg) => {
                        debug!(target: "sashiko::ai::usage", "{}", msg)
                    }
                    (WorkerStderrLevel::Debug, msg) => debug!("[review-bin] {}", msg),
                    (WorkerStderrLevel::AcpTrace, msg) => {
                        tracing::trace!(target: "sashiko::ai::acp_events", "[review-bin] {}", msg)
                    }
                }
            }
        });
    }

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("No stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("No stdout"))?;

    let stdin_writer = Arc::new(tokio::sync::Mutex::new(stdin));

    use std::time::Duration;
    use tokio::time::Instant as TokioInstant;
    use tokio::time::timeout_at;

    // Perform interaction with timeout
    let deadline = Arc::new(std::sync::Mutex::new(
        TokioInstant::now() + Duration::from_secs(settings.review.timeout_seconds),
    ));

    // Retry rate-limited and transient failures with the shared limiter rather
    // than an open-coded loop. A review is bounded by its activity deadline
    // rather than an attempt count, and time spent waiting out a rate limit is
    // credited back only when no sibling request is actively in flight.
    // Wrap concurrency and backoff decorators inside any outer response cache,
    // so cache hits do not acquire concurrency permits or consume rate-limit quota.
    let quota_manager = quota_manager.clone();
    let deadline_budget = Arc::new(crate::ai::backoff_provider::DeadlineBudget::new(
        deadline.clone(),
    ));
    let budget_for_watchdog = deadline_budget.clone();
    let llm_semaphore = llm_semaphore.clone();
    let provider: Arc<dyn AiProvider> = crate::ai::decorate_uncached(provider, move |p| {
        let limited: Arc<dyn AiProvider> = Arc::new(
            crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider::new(
                p.clone(),
                llm_semaphore.clone(),
            )
            .with_budget(Some(deadline_budget.clone()))
            .with_quota(Some(quota_manager.clone())),
        );
        let admitted = p.wrap_before_dispatch(limited, Some(deadline_budget.clone()));
        let backoff: Arc<dyn AiProvider> =
            Arc::new(crate::ai::backoff_provider::BackoffProvider::new(
                admitted,
                quota_manager.clone(),
                Some(deadline_budget.clone()),
            ));
        crate::workflow::WarmTurnGateProvider::wrap_if_needed(backoff)
    });

    let mut spawned_tasks = Vec::new();
    let conversations = crate::ai::conversation::Owned::new(provider.clone());
    let interaction_result =
        async {
            // Send initial payload
            let mut input_str = serde_json::to_string(input_payload)?;
            input_str.push('\n');
            {
                let mut writer = stdin_writer.lock().await;
                tokio::select! {
                    biased;
                    _ = stopping.cancelled() => return Err(WorkerShuttingDown.into()),
                    res = async {
                        writer.write_all(input_str.as_bytes()).await?;
                        writer.flush().await
                    } => res?,
                }
            }

            let reader = BufReader::new(stdout);
            let mut lines = reader.lines();
            let mut final_result: Option<Value> = None;

            let review_usage = Arc::new(Mutex::new(ReviewUsage::default()));

            let (abort_tx, mut abort_rx) = tokio::sync::mpsc::channel::<anyhow::Error>(1);
            let report_failure = {
                let totals = review_usage.clone();
                let limits = settings.review.clone();
                let abort = abort_tx.clone();
                Arc::new(move |model, count: AiUsage| {
                    let result = totals.lock().unwrap_or_else(|p| p.into_inner())
                        .charge([(model, count.clone())], Some(&count), &limits);
                    if let Err(err) = result {
                        // A full channel already has an abort queued.
                        let _ = abort.try_send(err.into());
                    }
                })
            };
            let mut cancel_interval = tokio::time::interval(Duration::from_secs(2));
            cancel_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                let current_deadline = budget_for_watchdog.current_deadline();

                tokio::select! {
                    biased;
                    _ = stopping.cancelled() => {
                        info!(
                            "Reviewer shutting down during active review of patchset {}; aborting worker",
                            patchset_id
                        );
                        return Err(WorkerShuttingDown.into());
                    }
                    Some(err) = abort_rx.recv() => {
                        return Err(err);
                    }
                    _ = cancel_interval.tick() => {
                        if !db.is_patchset_claim_active(patchset_id).await.unwrap_or(true) {
                            info!(
                                "Patchset {} was cancelled or superseded during active review; aborting worker",
                                patchset_id
                            );
                            return Err(ReviewError::Cancelled.into());
                        }
                    }
                    line_res = timeout_at(current_deadline, lines.next_line()) => {
                        let line_result = match line_res {
                            Ok(res) => res,
                            Err(_) => {
                                let new_deadline = budget_for_watchdog.current_deadline();
                                if new_deadline > tokio::time::Instant::now() {
                                    let remaining = new_deadline
                                        .saturating_duration_since(tokio::time::Instant::now());
                                    if remaining < Duration::from_millis(100) {
                                        tokio::time::sleep(Duration::from_millis(100)).await;
                                    }
                                    continue;
                                }
                                return Err(anyhow::anyhow!(
                                    "Review tool timed out (active time exceeded)"
                                ));
                            }
                        };

                        let line = match line_result {
                            Ok(Some(l)) => l,
                            Ok(None) => break,
                            Err(e) => {
                                tracing::error!("Error reading line from child: {}", e);
                                break;
                            }
                        };

                        // Try to parse as JSON
                        if let Ok(json_msg) = serde_json::from_str::<Value>(&line) {
                            if let Some(type_str) = json_msg.get("type").and_then(|v| v.as_str()) {
                                match type_str {
                                    "agent_tool_usages" if provider.uses_agent_tools() => {
                                        match agent_tool_usages(&json_msg["payload"], review_id, settings) {
                                            Ok(usages) => {
                                                // Persist before reading the final result: completion
                                                // closes the claim that guards this insert.
                                                if let Err(error) = db.create_tool_usages_batch(&usages).await {
                                                    warn!("Failed to record agent tool usage: {error}");
                                                }
                                            }
                                            Err(error) => warn!("Ignoring malformed agent tool usage: {error}"),
                                        }
                                    }
                                    "ai_request" | "ai_request_with_cache" => {
                                        if !db.is_patchset_claim_active(patchset_id).await.unwrap_or(true) {
                                            debug!(
                                                "Patchset {} was cancelled or superseded before AI request; aborting worker",
                                                patchset_id
                                            );
                                            return Err(ReviewError::Cancelled.into());
                                        }

                                        match db.mark_review_in_review_if_active(review_id).await {
                                            Ok(true) => {}
                                            Ok(false) => {
                                                debug!(
                                                    "Review {} for patchset {} was cancelled or deleted before AI request; aborting worker",
                                                    review_id, patchset_id
                                                );
                                                return Err(ReviewError::Cancelled.into());
                                            }
                                            Err(e) => {
                                                warn!(
                                                    "Failed to confirm In Review status for review {}: {}",
                                                    review_id, e
                                                );
                                            }
                                        }

                                        let tx_id = json_msg.get("tx_id").and_then(|v| v.as_u64()).unwrap_or(0);
                                        let payload = json_msg["payload"].clone();
                                        let endpoint = json_msg.get("agent_tools").cloned();
                                        let conversation_stop = payload.get("conversation_id")
                                            .and_then(|id| serde_json::from_value::<uuid::Uuid>(id.clone()).ok())
                                            .map(|id| conversations.track(id));

                                        let db_clone = db.clone();
                                        let provider_clone = provider.clone();
                                        let settings_clone = settings.clone();
                                        let stdin_clone = stdin_writer.clone();
                                        let usage = review_usage.clone();
                                        let report_failure = report_failure.clone();
                                        let abort_tx_clone = abort_tx.clone();

                                        let handle = tokio::spawn(async move {
                                            let req: AiRequest = match serde_json::from_value(payload) {
                                                Ok(r) => r,
                                                Err(e) => {
                                                    let _ = abort_tx_clone.send(anyhow::anyhow!("Failed to parse AiRequest payload: {}", e)).await;
                                                    return;
                                                }
                                            };

                                            if !provider_clone.uses_agent_tools() {
                                                let updates = extract_new_tool_output_updates(&req.messages);
                                                if !updates.is_empty() {
                                                    let _ = db_clone
                                                        .update_tool_usage_lengths_batch(
                                                            review_id,
                                                            &updates,
                                                        )
                                                        .await;
                                                }
                                            }

                                            let ctx_tag = req.context_tag.clone().unwrap_or_default();
                                            let generation = crate::ai::FAILED_USAGE.scope(report_failure, generate_for_worker(
                                                provider_clone.as_ref(), &req, endpoint, ctx_tag,
                                            ));
                                            let resp_payload = match conversation_stop {
                                                Some(stop) => tokio::select! {
                                                    biased;
                                                    _ = stop.cancelled() => return,
                                                    result = generation => result,
                                                },
                                                None => generation.await,
                                            };

                                            let reply = match resp_payload {
                                                Ok(p) => {
                                                    let provenance = provider_clone.response_provenance(&req);
                                                    let answer_model = provenance
                                                        .as_ref()
                                                        .map(|p| p.answer_model.clone())
                                                        .unwrap_or_else(|| provider_clone.response_model(&req));
                                                    let usage_by_model = provenance
                                                        .map(|p| p.usage_by_model)
                                                        .unwrap_or_else(|| vec![(answer_model.clone(), p.usage.clone().unwrap_or_default())]);
                                                    let charge = usage.lock().unwrap_or_else(|p| p.into_inner())
                                                        .charge(usage_by_model, p.usage.as_ref(), &settings_clone.review);
                                                    if let Err(err) = charge {
                                                        let _ = abort_tx_clone.send(err.into()).await;
                                                        return;
                                                    }

                                                    if let Some(tool_calls) = &p.tool_calls
                                                        && !tool_calls.is_empty()
                                                    {
                                                        let usages: Vec<crate::db::ToolUsage> =
                                                            tool_calls
                                                                .iter()
                                                                .map(|call| crate::db::ToolUsage {
                                                                    review_id,
                                                                    provider: settings_clone
                                                                        .ai
                                                                        .provider
                                                                        .clone(),
                                                                    model: answer_model.clone(),
                                                                    tool_name: call
                                                                        .function_name
                                                                        .clone(),
                                                                    arguments: Some(
                                                                        call.arguments.to_string(),
                                                                    ),
                                                                    output_length: 0,
                                                                })
                                                                .collect();
                                                        let _ = db_clone
                                                            .create_tool_usages_batch(&usages)
                                                            .await;
                                                    }

                                                    Some(json!({
                                                        "type": "ai_response",
                                                        "tx_id": tx_id,
                                                        "payload": p
                                                    }))
                                                }
                                                Err(e) => {
                                                    let class = classify_ai_error(&e);
                                                    let message = format!("{e:#}");
                                                    let payload = RemoteAiErrorPayload::new(
                                                        message,
                                                        class,
                                                        crate::ai::codex_cli::is_incomplete_error(&e),
                                                    );
                                                    let reply = json!({
                                                        "type": "error",
                                                        "tx_id": tx_id,
                                                        "payload": payload
                                                    });

                                                    let mut reply_str = serde_json::to_string(&reply).unwrap();
                                                    reply_str.push('\n');
                                                    {
                                                        let mut writer = stdin_clone.lock().await;
                                                        if let Err(e) = writer.write_all(reply_str.as_bytes()).await {
                                                            error!("Failed to write AI response to child: {}", e);
                                                        }
                                                        let _ = writer.flush().await;
                                                    }

                                                    None
                                                }
                                            };

                                            if let Some(reply) = reply {
                                                let mut reply_str = serde_json::to_string(&reply).unwrap();
                                                reply_str.push('\n');
                                                {
                                                    let mut writer = stdin_clone.lock().await;
                                                    if let Err(e) = writer.write_all(reply_str.as_bytes()).await {
                                                        error!("Failed to write AI response to child: {}", e);
                                                    }
                                                    let _ = writer.flush().await;
                                                }
                                            }
                                        });
                                        spawned_tasks.push(AbortOnDropHandle::new(handle));
                                    }
                                    "ai_conversation" => {
                                        let result = match serde_json::from_value::<crate::ai::conversation::Event>(json_msg["payload"].clone()) {
                                            Ok(event) => conversations.apply(event).await,
                                            Err(error) => Err(error.into()),
                                        };
                                        if let Err(error) = result {
                                            warn!(%error, "Rejected conversation lifecycle event");
                                        }
                                    }
                                    "ai_forget" => {
                                        // The worker rejected, or was cut off in, an answer this
                                        // side served. Drop it from the cache so a retry asks the
                                        // model again. Handled inline so that it is done before
                                        // anything the worker sends after it.
                                        match serde_json::from_value::<AiRequest>(json_msg["payload"].clone()) {
                                            Ok(req) => {
                                                // Under the request's log context, as for ai_request,
                                                // so the cache's log line names the review.
                                                let ctx_tag = req.context_tag.clone().unwrap_or_default();
                                                crate::ai::LOG_CONTEXT.scope(ctx_tag, provider.forget(&req)).await
                                            }
                                            Err(e) => tracing::warn!("Ignoring malformed ai_forget: {}", e),
                                        }
                                    }
                                    _ => {
                                        // Unknown type. Assume it's result if it matches result structure.
                                        if json_msg.get("patchset_id").is_some() {
                                            final_result = Some(json_msg);
                                            break;
                                        }
                                    }
                                }
                            } else {
                                // No type. Result?
                                if json_msg.get("patchset_id").is_some() {
                                    final_result = Some(json_msg);
                                    break;
                                }
                            }
                        } else {
                            // Malformed IPC can include tool credentials.
                            warn!(bytes = line.len(), "Ignoring unrecognized review tool stdout");
                        }
                    }
                }
            }

            if let Ok(err) = abort_rx.try_recv() {
                return Err(err);
            }

            // Return result
            if let Some(mut res) = final_result {
                let usage = review_usage.lock().unwrap_or_else(|poison| poison.into_inner());
                res["model_usage"] = serde_json::to_value(&usage.by_model)?;
                if usage.charged {
                    res["tokens_in"] = json!(usage.total.prompt_tokens);
                    res["tokens_out"] = json!(usage.total.completion_tokens);
                    res["tokens_cached"] = json!(usage.total.cached_tokens.unwrap_or(0));
                }
                Ok(res)
            } else {
                Err(anyhow::anyhow!("Review tool finished without valid result"))
            }
        }
        .await;

    // Abort all spawned AI request tasks to drop their stdin clones
    drop(conversations);
    for task in spawned_tasks {
        task.abort();
    }

    {
        // Shutdown and drop the stdin writer explicitly
        if let Ok(mut writer) = stdin_writer.try_lock() {
            let _ = writer.shutdown().await;
        }
    }
    drop(stdin_writer);

    let timed_out = match &interaction_result {
        Err(e) => e
            .to_string()
            .contains("Review tool timed out (active time exceeded)"),
        Ok(_) => false,
    };
    let shutting_down = stopping.is_cancelled()
        || matches!(
            &interaction_result,
            Err(e) if e.downcast_ref::<WorkerShuttingDown>().is_some()
        );
    let cancelled = match &interaction_result {
        Err(e) => e
            .downcast_ref::<ReviewError>()
            .is_some_and(|re| matches!(re, ReviewError::Cancelled)),
        Ok(_) => false,
    };
    let budget_exceeded = match &interaction_result {
        Err(e) => e
            .downcast_ref::<ReviewError>()
            .is_some_and(|re| matches!(re, ReviewError::BudgetExceeded(_))),
        Ok(_) => false,
    };

    if timed_out {
        error!(
            "Review tool timed out after {} active seconds. Terminating process.",
            settings.review.timeout_seconds
        );
        terminate_worker_child(&mut child, &mut worker_group).await;
    } else if shutting_down {
        info!(
            "Review tool aborted because reviewer is shutting down for patchset {}. Terminating process.",
            patchset_id
        );
        terminate_worker_child(&mut child, &mut worker_group).await;
    } else if cancelled {
        info!(
            "Review tool aborted because patchset {} was cancelled. Terminating process.",
            patchset_id
        );
        terminate_worker_child(&mut child, &mut worker_group).await;
    } else if budget_exceeded {
        error!(
            "Review tool aborted because patchset {} exceeded token budget. Terminating process.",
            patchset_id
        );
        terminate_worker_child(&mut child, &mut worker_group).await;
    } else {
        let _ = child.wait().await; // Reap zombie
        worker_group.disarm();
    }

    match interaction_result {
        Ok(json) => {
            if !db
                .mark_review_in_review_if_active(review_id)
                .await
                .unwrap_or(true)
            {
                debug!(
                    "Review {} for patchset {} was cancelled or superseded before persisting patch application status; aborting worker",
                    review_id, patchset_id
                );
                return Err(ReviewError::Cancelled.into());
            }

            // Update DB with patch statuses if final_result available
            if let Some(patches) = json["patches"].as_array() {
                for p in patches {
                    let idx = p["index"].as_i64().unwrap_or(0);
                    let status = p["status"].as_str().unwrap_or("error");

                    let stderr_str = p["stderr"].as_str().unwrap_or("");
                    let stdout_str = p["stdout"].as_str().unwrap_or("");
                    let am_error = p["am_error"].as_str().unwrap_or("");

                    let mut full_log = String::new();
                    if !am_error.is_empty() {
                        full_log.push_str("git am error:\n");
                        full_log.push_str(am_error);
                        full_log.push_str("\n\n");
                    }
                    if !stdout_str.is_empty() {
                        full_log.push_str("stdout:\n");
                        full_log.push_str(stdout_str);
                        full_log.push('\n');
                    }
                    if !stderr_str.is_empty() {
                        full_log.push_str("stderr:\n");
                        full_log.push_str(stderr_str);
                    }

                    let error_msg = if full_log.trim().is_empty() {
                        None
                    } else {
                        Some(full_log.as_str())
                    };

                    if let Err(e) = db
                        .update_patch_application_status(patchset_id, idx, status, error_msg)
                        .await
                    {
                        error!(
                            "Failed to update patch status for ps={} idx={}: {}",
                            patchset_id, idx, e
                        );
                    }
                }
            }
            Ok(json)
        }
        Err(e) => Err(e),
    }
}
impl Reviewer {
    /// Whether `patch_author` is Sashiko itself or an author the policy
    /// ignores, so that nothing is sent in answer to the patch.
    fn is_bot_loop_author(
        policy: &EmailPolicyConfig,
        patch_author: &str,
        sender_address: &str,
    ) -> bool {
        let sashiko_bare = crate::email_policy::extract_bare_email(sender_address);
        let author_bare = crate::email_policy::extract_bare_email(patch_author);
        EmailRouter::is_ignored_author(policy, patch_author)
            || (!sashiko_bare.is_empty()
                && !author_bare.is_empty()
                && (author_bare == sashiko_bare
                    || patch_author.to_ascii_lowercase().contains(&sashiko_bare)))
    }

    /// The dashboard link for part `index` of the patchset whose
    /// Message-ID, without angle brackets, is `patchset_msg_id_clean`.
    fn patch_target_url(ctx: &ReviewContext, patchset_msg_id_clean: &str, index: i64) -> String {
        let domain = if ctx.settings.project.domain.is_empty() {
            "sashiko.dev"
        } else {
            ctx.settings.project.domain.as_str()
        };
        format!(
            "https://{}/#/patchset/{}?part={}",
            domain, patchset_msg_id_clean, index
        )
    }

    /// Queues one Patchwork check for the patch mail `msg_id`, through
    /// whichever of the API and email modes `pw_policy` configures.
    async fn queue_patchwork_check(
        ctx: &ReviewContext,
        patchset_id: i64,
        pw_policy: &crate::email_policy::PatchworkPolicy,
        check_result: &crate::patchwork::PatchworkCheckResult,
        msg_id: &str,
        patch_subject: &str,
        target_url: &str,
    ) -> Result<()> {
        // API mode: insert into patchwork_outbox for retry-queued delivery
        if let Some(api_url) = &pw_policy.api_url {
            let pw_status = if ctx.settings.smtp.as_ref().is_some_and(|s| s.dry_run) {
                "Dry-Run"
            } else {
                "Pending"
            };
            ctx.db
                .insert_patchwork_outbox(
                    patchset_id,
                    pw_status,
                    msg_id,
                    api_url,
                    &check_result.state,
                    &check_result.description,
                    target_url,
                    "sashiko",
                )
                .await?;
        }

        // Email mode: queue structured notification via email outbox
        if let Some(email_addr) = &pw_policy.email {
            let (pw_subject, pw_body) = crate::patchwork::compose_patchwork_email(
                msg_id,
                &check_result.state,
                &check_result.description,
                target_url,
                patch_subject,
            );
            let pw_email_status = match &ctx.settings.smtp {
                None => "Disabled",
                Some(s) if s.dry_run => "Dry-Run",
                _ => "Pending",
            };
            ctx.db
                .insert_patchwork_notification(
                    patchset_id,
                    pw_email_status,
                    email_addr,
                    &pw_subject,
                    msg_id.trim_matches(|c| c == '<' || c == '>'),
                    msg_id.trim_matches(|c| c == '<' || c == '>'),
                    &pw_body,
                )
                .await?;
        }

        // Neither mode configured but patchwork enabled
        if pw_policy.api_url.is_none() && pw_policy.email.is_none() {
            tracing::warn!("Patchwork enabled but no api_url or email provided");
        }
        Ok(())
    }

    /// Posts the Patchwork check for a patch that inherited a clean
    /// verdict. A patch the model reviewed clean gets its check through
    /// queue_notifications; without this one the inherited patch would
    /// show no Sashiko check at all. No mail is queued: the verdict is
    /// not news, and the author already has the earlier review.
    async fn queue_inherited_patchwork_check(
        ctx: &ReviewContext,
        patchset_id: i64,
        patch_message_id: &str,
        patchset_message_id: &str,
        index: i64,
    ) -> Result<()> {
        let Some(msg_details) = ctx
            .db
            .get_message_details_by_msgid(patch_message_id)
            .await?
        else {
            return Ok(());
        };
        let policy = EmailPolicyConfig::load_async(&ctx.settings.review.email_policy_path)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse email policy: {}", e))?;
        let sender_address = ctx
            .settings
            .smtp
            .as_ref()
            .map(|s| s.sender_address.as_str())
            .unwrap_or("sashiko-bot@localhost");
        let patch_author = msg_details.author.unwrap_or_default();
        if Self::is_bot_loop_author(&policy, &patch_author, sender_address) {
            return Ok(());
        }
        let to_list =
            crate::patch::split_address_list(msg_details.to.as_deref().unwrap_or_default());
        let cc_list =
            crate::patch::split_address_list(msg_details.cc.as_deref().unwrap_or_default());
        let patch_subject = msg_details.subject.unwrap_or_default();
        let target_url = Self::patch_target_url(
            ctx,
            patchset_message_id.trim_matches(|c| c == '<' || c == '>'),
            index,
        );
        let check_result = crate::patchwork::PatchworkCheckResult::inherited_clean();
        for pw_policy in &EmailRouter::resolve_patchwork(&policy, &to_list, &cc_list) {
            Self::queue_patchwork_check(
                ctx,
                patchset_id,
                pw_policy,
                &check_result,
                patch_message_id,
                &patch_subject,
                &target_url,
            )
            .await?;
        }
        Ok(())
    }

    /// Queues the Patchwork check for part `index` once its inherited
    /// verdict is recorded. An embargoed patchset holds the check back with
    /// everything else; queue_patchset_notifications sends it on release.
    async fn queue_inherited_check_unless_embargoed(
        ctx: &ReviewContext,
        patchset_id: i64,
        input_payload: &Value,
        index: i64,
        embargo_until: Option<i64>,
    ) -> Result<()> {
        if embargo_until.is_some() {
            return Ok(());
        }
        let Some(patch_msg_id) = input_payload["patches"]
            .as_array()
            .and_then(|arr| arr.iter().find(|p| p["index"] == index))
            .and_then(|p| p["message_id"].as_str())
            .filter(|s| !s.is_empty())
        else {
            return Ok(());
        };
        let patchset_msg_id = input_payload["message_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(patch_msg_id);
        Self::queue_inherited_patchwork_check(
            ctx,
            patchset_id,
            patch_msg_id,
            patchset_msg_id,
            index,
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn queue_notifications(
        ctx: &ReviewContext,
        patchset_id: i64,
        review_id: Option<i64>,
        patch_id: i64,
        patch_message_id: &str,
        patchset_message_id: &str,
        index: i64,
        inline_review: &str,
        findings: Option<&Vec<Value>>,
        summary: &str,
    ) -> Result<()> {
        Self::queue_notifications_for_patch(
            ctx,
            patchset_id,
            review_id,
            patch_id,
            patch_message_id,
            patchset_message_id,
            index,
            inline_review,
            findings,
            summary,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn queue_notifications_for_patch(
        ctx: &ReviewContext,
        patchset_id: i64,
        _review_id: Option<i64>,
        patch_id: i64,
        patch_message_id: &str,
        patchset_message_id: &str,
        index: i64,
        inline_review: &str,
        findings: Option<&Vec<Value>>,
        _summary: &str,
        defer_positive_to_series: bool,
    ) -> Result<()> {
        let sender_address = match &ctx.settings.smtp {
            Some(s) => s.sender_address.clone(),
            None => {
                debug!("SMTP not configured, recording email as disabled.");
                "sashiko-bot@localhost".to_string()
            }
        };

        let mut new_findings = Vec::new();
        if let Some(findings_arr) = findings {
            for f in findings_arr {
                let preexisting = f
                    .get("preexisting")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !preexisting {
                    new_findings.push(f.clone());
                }
            }
        }

        let total_issues_count = new_findings.len();

        let msg_id = patch_message_id;
        let msg_id_clean = msg_id.trim_matches(|c| c == '<' || c == '>');
        let patchset_msg_id = patchset_message_id;
        let patchset_msg_id_clean = patchset_msg_id.trim_matches(|c| c == '<' || c == '>');

        let msg_details = match ctx.db.get_message_details_by_msgid(msg_id).await? {
            Some(d) => d,
            None => return Ok(()),
        };

        // Related pre-existing bugs recorded for this patch. Including the
        // ones already stamped as mailed is safe: the outbox never replaces a
        // sent email of a patch, so they can only refresh an unsent one.
        let related = ctx.db.preexisting_disclosures_for_patch(msg_id).await?;

        let references_hdr = match &msg_details.references_hdr {
            Some(refs) if !refs.trim().is_empty() => {
                format!("{} {}", refs.trim(), msg_id_clean)
            }
            _ => msg_id_clean.to_string(),
        };

        let policy = EmailPolicyConfig::load_async(&ctx.settings.review.email_policy_path)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse email policy: {}", e))?;

        let to_list =
            crate::patch::split_address_list(msg_details.to.as_deref().unwrap_or_default());
        let cc_list =
            crate::patch::split_address_list(msg_details.cc.as_deref().unwrap_or_default());

        let patch_author = msg_details.author.unwrap_or_default();
        let patch_subject = msg_details.subject.unwrap_or_default();

        if Self::is_bot_loop_author(&policy, &patch_author, &sender_address) {
            debug!(
                "Bot loop guard muted notifications for patch {}/{} (ID: {}) from {:?}",
                patchset_id, index, patch_id, patch_author
            );
            let outcome = ctx
                .db
                .insert_review_email_outbox_outcome(
                    patch_id,
                    "Muted",
                    "[]",
                    "[]",
                    "Muted",
                    msg_id_clean,
                    &references_hdr,
                    "Muted by bot loop guard",
                    None,
                    0,
                )
                .await?;
            if outcome != crate::db::ReviewOutboxInsert::Embargoed {
                ctx.db
                    .release_preexisting_reservations_for_patchset(patchset_id, msg_id)
                    .await?;
            }
            return Ok(());
        }

        let domain = if ctx.settings.project.domain.is_empty() {
            "sashiko.dev"
        } else {
            ctx.settings.project.domain.as_str()
        };
        let target_url = format!(
            "https://{}/#/patchset/{}?part={}",
            domain, patchset_msg_id_clean, index
        );

        let patchwork_policies =
            crate::email_router::EmailRouter::resolve_patchwork(&policy, &to_list, &cc_list);

        let findings_slice = findings.map(|f| f.as_slice()).unwrap_or(&[]);

        for pw_policy in &patchwork_policies {
            let check_result =
                crate::patchwork::PatchworkCheckResult::from_policy(pw_policy, findings_slice);
            Self::queue_patchwork_check(
                ctx,
                patchset_id,
                pw_policy,
                &check_result,
                msg_id,
                &patch_subject,
                &target_url,
            )
            .await?;
        }

        let action = EmailRouter::resolve_recipients(
            &policy,
            &to_list,
            &cc_list,
            &patch_author,
            &sender_address,
        );

        if total_issues_count == 0 && related.is_empty() {
            if defer_positive_to_series {
                debug!(
                    "No issues found for patch {}/{} (ID: {}), deferring positive notification to series summary.",
                    patchset_id, index, patch_id
                );
                ctx.db
                    .insert_email_outbox(
                        patch_id,
                        "Skipped",
                        "[]",
                        "[]",
                        "Skipped",
                        msg_id_clean,
                        &references_hdr,
                        "Covered by series summary email",
                    )
                    .await?;
                return Ok(());
            }

            let mut sent_positive_review = false;
            if let Some((pos_to, pos_cc)) = EmailRouter::resolve_positive_recipients(
                &policy,
                &to_list,
                &cc_list,
                &patch_author,
                &sender_address,
            ) {
                let mut body_head = String::new();
                if let Some(body) = &msg_details.body {
                    let mut commit_msg_lines = Vec::new();
                    for line in body.lines() {
                        if line == "---" || line.starts_with("diff --git ") {
                            break;
                        }
                        commit_msg_lines.push(line);
                    }

                    let mut sob_index = None;
                    for (i, line) in commit_msg_lines.iter().enumerate().rev() {
                        if line.to_lowercase().starts_with("signed-off-by:") {
                            sob_index = Some(i);
                            break;
                        }
                    }

                    let end_index = sob_index.unwrap_or(commit_msg_lines.len().saturating_sub(1));
                    if !commit_msg_lines.is_empty() && end_index < commit_msg_lines.len() {
                        let head_lines = &commit_msg_lines[0..=end_index];
                        if head_lines.len() > 30 {
                            let top = 15;
                            let bottom = 5;
                            for line in &head_lines[0..top] {
                                body_head.push_str("> ");
                                body_head.push_str(line);
                                body_head.push('\n');
                            }
                            body_head.push_str("> [ ... ]\n");
                            for line in &head_lines
                                [head_lines.len().saturating_sub(bottom)..head_lines.len()]
                            {
                                body_head.push_str("> ");
                                body_head.push_str(line);
                                body_head.push('\n');
                            }
                        } else {
                            for line in head_lines {
                                body_head.push_str("> ");
                                body_head.push_str(line);
                                body_head.push('\n');
                            }
                        }
                    }
                }

                if !body_head.is_empty() {
                    let to_json =
                        serde_json::to_string(&pos_to).unwrap_or_else(|_| "[]".to_string());
                    let cc_json =
                        serde_json::to_string(&pos_cc).unwrap_or_else(|_| "[]".to_string());
                    let subject_prefix = if patch_subject.to_lowercase().starts_with("re:") {
                        ""
                    } else {
                        "Re: "
                    };
                    let final_subject = format!("{}{}", subject_prefix, patch_subject);
                    let final_body = format!(
                        "{}\nSashiko has reviewed this patch and found no issues.\n\n-- \nSashiko AI review · {}\n",
                        body_head, target_url
                    );

                    let status = match &ctx.settings.smtp {
                        None => "Disabled",
                        Some(s) if s.dry_run => "Dry-Run",
                        _ => "Pending",
                    };

                    ctx.db
                        .insert_email_outbox(
                            patch_id,
                            status,
                            &to_json,
                            &cc_json,
                            &final_subject,
                            msg_id_clean,
                            &references_hdr,
                            &final_body,
                        )
                        .await?;
                    sent_positive_review = true;
                }
            }

            if !sent_positive_review {
                debug!(
                    "No issues found for patch {}/{} (ID: {}), skipping email.",
                    patchset_id, index, patch_id
                );
                ctx.db
                    .insert_email_outbox(
                        patch_id,
                        "Skipped",
                        "[]",
                        "[]",
                        "Skipped",
                        msg_id_clean,
                        &references_hdr,
                        "Skipped due to no findings",
                    )
                    .await?;
            }
            return Ok(());
        }

        match action {
            EmailAction::Mute => {
                debug!(
                    "Email policy muted email for patch {}/{} (ID: {})",
                    patchset_id, index, patch_id
                );
                let outcome = ctx
                    .db
                    .insert_review_email_outbox_outcome(
                        patch_id,
                        "Muted",
                        "[]",
                        "[]",
                        "Muted",
                        msg_id_clean,
                        &references_hdr,
                        "Muted by policy",
                        None,
                        related.len(),
                    )
                    .await?;
                if outcome != crate::db::ReviewOutboxInsert::Embargoed {
                    ctx.db
                        .release_preexisting_reservations_for_patchset(patchset_id, msg_id)
                        .await?;
                }
            }
            EmailAction::Send { to, cc, .. } => {
                let to_json = serde_json::to_string(&to)?;
                let cc_json = serde_json::to_string(&cc)?;

                let subject_prefix = if patch_subject.to_lowercase().starts_with("re:") {
                    ""
                } else {
                    "Re: "
                };
                let final_subject = format!("{}{}", subject_prefix, patch_subject);

                let msg_id_clean = msg_id.trim_matches(|c| c == '<' || c == '>');
                let (start_ref, body) =
                    crate::related_preexisting::compose_inline_review_with_related(
                        inline_review,
                        total_issues_count > 0,
                        &related,
                        domain,
                    );

                let mut header = String::new();

                if total_issues_count > 0 {
                    header.push_str(&crate::email_text::findings_header(total_issues_count));

                    let mut sorted_findings = new_findings.clone();
                    let sort_by_severity = |a: &Value, b: &Value| {
                        let sev_a = Severity::from_str(
                            a.get("severity").and_then(|v| v.as_str()).unwrap_or("Low"),
                        );
                        let sev_b = Severity::from_str(
                            b.get("severity").and_then(|v| v.as_str()).unwrap_or("Low"),
                        );
                        sev_b.cmp(&sev_a)
                    };

                    sorted_findings.sort_by(sort_by_severity);

                    let format_finding = |f: &Value| {
                        let problem = f
                            .get("problem")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown issue")
                            .trim();
                        let severity = f
                            .get("severity")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown");
                        crate::email_text::bullet(severity, problem)
                    };

                    for f in &sorted_findings {
                        header.push_str(&format_finding(f));
                    }

                    header.push_str(&crate::related_preexisting::related_email_header_from(
                        total_issues_count,
                        &related,
                        start_ref,
                    ));
                    header.push_str("--\n\n");
                } else {
                    header.push_str(&crate::related_preexisting::related_email_header_from(
                        0, &related, start_ref,
                    ));
                }

                let mut footer = String::new();

                footer.push_str(&format!("\n\n-- \nSashiko AI review · {}", target_url));

                let final_body = format!("{}{}{}", header, body, footer);

                let status = match &ctx.settings.smtp {
                    None => "Disabled",
                    Some(s) if s.dry_run => "Dry-Run",
                    _ => "Pending",
                };

                // A Pending email stamps the related bugs as mailed in the same
                // transaction that queues it.
                let outcome = ctx
                    .db
                    .insert_review_email_outbox_outcome(
                        patch_id,
                        status,
                        &to_json,
                        &cc_json,
                        &final_subject,
                        msg_id_clean,
                        &references_hdr,
                        &final_body,
                        (!related.is_empty()).then_some(msg_id),
                        related.len(),
                    )
                    .await?;

                // Anything but a queued Pending email (or a write deferred by
                // an active embargo) lets a later review report the bugs: a
                // disabled or dry-run email is never sent, and an email that
                // was not queued (the patch already has an unreplaceable one)
                // does not carry them. Leaving unstamped rows when Embargoed
                // prevents CLEAN_PATCHSET_PREDICATE from releasing a
                // disclosure-only patchset early and preserves them for
                // embargo release. Releasing only drops unstamped rows, and a
                // Pending email stamps its rows in the transaction that queues
                // it, so no mailed bug is released; a superseded worker is
                // fenced out of the release.
                if !related.is_empty()
                    && outcome != crate::db::ReviewOutboxInsert::Embargoed
                    && (outcome != crate::db::ReviewOutboxInsert::Queued || status != "Pending")
                {
                    ctx.db
                        .release_preexisting_reservations_for_patchset(patchset_id, msg_id)
                        .await?;
                }

                debug!(
                    "Queued email for patch {}/{} (ID: {})",
                    patchset_id, index, patch_id
                );
            }
        }
        Ok(())
    }

    async fn resolve_patchset_reply_context(
        ctx: &ReviewContext,
        patchset: &PatchsetRow,
    ) -> Result<Option<PatchsetReplyContext>> {
        if patchset.mr_url.is_some() {
            return Ok(None);
        }

        let Some(target_msg) = ctx
            .db
            .get_patchset_reply_target_message(patchset.id, patchset.message_id.as_deref())
            .await?
        else {
            return Ok(None);
        };

        let policy = EmailPolicyConfig::load_async(&ctx.settings.review.email_policy_path)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse email policy: {}", e))?;

        let sender_address = match &ctx.settings.smtp {
            Some(s) => s.sender_address.clone(),
            None => "sashiko-bot@localhost".to_string(),
        };

        let mut to_list =
            crate::patch::split_address_list(target_msg.to.as_deref().unwrap_or_default());
        let mut cc_list =
            crate::patch::split_address_list(target_msg.cc.as_deref().unwrap_or_default());
        if to_list.is_empty()
            && cc_list.is_empty()
            && let Some(info) = ctx.db.get_patchset_gate_info(patchset.id).await?
        {
            to_list = crate::patch::split_address_list(info.to_recipients.as_deref().unwrap_or(""));
            cc_list = crate::patch::split_address_list(info.cc_recipients.as_deref().unwrap_or(""));
        }

        let author = target_msg
            .author
            .filter(|a| !a.trim().is_empty())
            .or_else(|| patchset.author.clone())
            .unwrap_or_default();
        let raw_subject = target_msg
            .subject
            .filter(|s| !s.trim().is_empty())
            .or_else(|| patchset.subject.clone())
            .unwrap_or_default();

        let msg_id_clean = target_msg
            .message_id
            .trim_matches(|c| c == '<' || c == '>')
            .to_string();
        let references_hdr = match &target_msg.references_hdr {
            Some(refs) if !refs.trim().is_empty() => {
                format!("{} {}", refs.trim(), msg_id_clean)
            }
            _ => msg_id_clean.clone(),
        };
        let reply_subject = if raw_subject.to_ascii_lowercase().starts_with("re:") {
            raw_subject
        } else {
            format!("Re: {raw_subject}")
        };

        let domain = if ctx.settings.project.domain.is_empty() {
            "sashiko.dev"
        } else {
            ctx.settings.project.domain.as_str()
        };
        let patchset_msg_id_clean = patchset
            .message_id
            .as_deref()
            .unwrap_or(&target_msg.message_id)
            .trim_matches(|c| c == '<' || c == '>');
        let target_url = format!("https://{domain}/#/patchset/{patchset_msg_id_clean}");

        let outbox_status = match &ctx.settings.smtp {
            None => "Disabled",
            Some(s) if s.dry_run => "Dry-Run",
            _ => "Pending",
        };

        Ok(Some(PatchsetReplyContext {
            policy,
            sender_address,
            to_list,
            cc_list,
            author,
            reply_subject,
            in_reply_to: msg_id_clean,
            references_hdr,
            target_url,
            outbox_status,
        }))
    }

    async fn queue_patchset_summary_email(
        ctx: &ReviewContext,
        patchset: &PatchsetRow,
    ) -> Result<()> {
        let Some(reply_ctx) = Self::resolve_patchset_reply_context(ctx, patchset).await? else {
            return Ok(());
        };
        if Self::is_bot_loop_author(
            &reply_ctx.policy,
            &reply_ctx.author,
            &reply_ctx.sender_address,
        ) {
            return Ok(());
        }

        let Some((pos_to, pos_cc)) = EmailRouter::resolve_positive_recipients(
            &reply_ctx.policy,
            &reply_ctx.to_list,
            &reply_ctx.cc_list,
            &reply_ctx.author,
            &reply_ctx.sender_address,
        ) else {
            return Ok(());
        };

        let diffs = ctx.db.get_patch_diffs(patchset.id).await?;
        if diffs.len() <= 1 {
            return Ok(());
        }

        let completed_reviews = Self::latest_completed_reviews_by_part(
            ctx.db
                .get_completed_reviews_for_release(patchset.id)
                .await?,
        );
        let reviews_by_patch: HashMap<i64, crate::db::ReleaseReview> = completed_reviews
            .into_iter()
            .map(|r| (r.patch_id, r))
            .collect();
        let inherited_indices: std::collections::HashSet<i64> = ctx
            .db
            .get_inherited_clean_patches(patchset.id)
            .await?
            .into_iter()
            .map(|(_, idx)| idx)
            .collect();

        let outbox_related = ctx
            .db
            .get_patch_related_preexisting_counts(patchset.id)
            .await?;

        let mut outcomes = Vec::with_capacity(diffs.len());
        for (patch_id, part_index, _diff, subject, _auth, _date, patch_msg_id) in &diffs {
            let kind = if let Some(review) = reviews_by_patch.get(patch_id) {
                let mut critical = 0usize;
                let mut high = 0usize;
                let mut medium = 0usize;
                let mut low = 0usize;
                for f in &review.findings {
                    let preexisting = f
                        .get("preexisting")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if preexisting {
                        continue;
                    }
                    match Severity::from_str(
                        f.get("severity").and_then(Value::as_str).unwrap_or("Low"),
                    ) {
                        Severity::Critical => critical += 1,
                        Severity::High => high += 1,
                        Severity::Medium => medium += 1,
                        Severity::Low | Severity::Unknown => low += 1,
                    }
                }
                let related_preexisting = match outbox_related.get(patch_id).copied() {
                    Some(count) if count > 0 => count,
                    _ => ctx
                        .db
                        .preexisting_disclosures_for_patch(patch_msg_id)
                        .await?
                        .len(),
                };
                if critical + high + medium + low > 0 || related_preexisting > 0 {
                    crate::email_text::SeriesPatchOutcomeKind::WithIssues {
                        critical,
                        high,
                        medium,
                        low,
                        related_preexisting,
                    }
                } else {
                    crate::email_text::SeriesPatchOutcomeKind::Clean
                }
            } else if inherited_indices.contains(part_index) {
                crate::email_text::SeriesPatchOutcomeKind::Clean
            } else {
                crate::email_text::SeriesPatchOutcomeKind::Skipped
            };

            outcomes.push(crate::email_text::SeriesPatchOutcome {
                part_index: *part_index,
                subject: subject.clone(),
                kind,
            });
        }

        let separate_replies_sent = matches!(
            EmailRouter::resolve_recipients(
                &reply_ctx.policy,
                &reply_ctx.to_list,
                &reply_ctx.cc_list,
                &reply_ctx.author,
                &reply_ctx.sender_address,
            ),
            EmailAction::Send { .. }
        );

        let Some(body) = crate::email_text::compose_patchset_summary_email(
            &outcomes,
            separate_replies_sent,
            &reply_ctx.target_url,
        ) else {
            return Ok(());
        };

        let to_json = serde_json::to_string(&pos_to)?;
        let cc_json = serde_json::to_string(&pos_cc)?;
        ctx.db
            .insert_patchset_email_outbox(
                patchset.id,
                crate::db::EmailKind::PatchsetSummary,
                reply_ctx.outbox_status,
                &to_json,
                &cc_json,
                &reply_ctx.reply_subject,
                &reply_ctx.in_reply_to,
                &reply_ctx.references_hdr,
                &body,
            )
            .await?;

        debug!(
            "Queued consolidated series summary email for patchset {}",
            patchset.id
        );
        Ok(())
    }

    async fn queue_patchset_failure_email(
        ctx: &ReviewContext,
        patchset: &PatchsetRow,
        notice: PatchsetFailureNotice<'_>,
    ) -> Result<()> {
        let Some(reply_ctx) = Self::resolve_patchset_reply_context(ctx, patchset).await? else {
            return Ok(());
        };
        if Self::is_bot_loop_author(
            &reply_ctx.policy,
            &reply_ctx.author,
            &reply_ctx.sender_address,
        ) {
            return Ok(());
        }

        let Some((fail_to, fail_cc)) = EmailRouter::resolve_failure_recipients(
            &reply_ctx.policy,
            &reply_ctx.to_list,
            &reply_ctx.cc_list,
            &reply_ctx.author,
            &reply_ctx.sender_address,
        ) else {
            return Ok(());
        };

        let body = match notice {
            PatchsetFailureNotice::ApplyFailed {
                total_patches,
                attempts,
            } => crate::email_text::compose_apply_failure_email(
                total_patches,
                attempts,
                &reply_ctx.target_url,
            ),
            PatchsetFailureNotice::ReviewFailed {
                total_patches,
                failed_patch_indices,
            } => crate::email_text::compose_review_failure_email(
                total_patches,
                failed_patch_indices,
                &reply_ctx.target_url,
            ),
        };

        let to_json = serde_json::to_string(&fail_to)?;
        let cc_json = serde_json::to_string(&fail_cc)?;
        ctx.db
            .insert_patchset_email_outbox(
                patchset.id,
                crate::db::EmailKind::PatchsetFailure,
                reply_ctx.outbox_status,
                &to_json,
                &cc_json,
                &reply_ctx.reply_subject,
                &reply_ctx.in_reply_to,
                &reply_ctx.references_hdr,
                &body,
            )
            .await?;

        debug!(
            "Queued opt-in failure notification email for patchset {}",
            patchset.id
        );
        Ok(())
    }
}

struct BaselineWorktreeOutcome {
    found: Option<(i64, GitWorktree, String)>,
    patch_commits: HashMap<i64, String>,
    logs_json: String,
    failure_summaries: Vec<crate::email_text::ApplyFailureSummary>,
}

enum PatchsetFailureNotice<'a> {
    ApplyFailed {
        total_patches: usize,
        attempts: &'a [crate::email_text::ApplyFailureSummary],
    },
    ReviewFailed {
        total_patches: usize,
        failed_patch_indices: &'a [i64],
    },
}

struct PatchsetReplyContext {
    policy: EmailPolicyConfig,
    sender_address: String,
    to_list: Vec<String>,
    cc_list: Vec<String>,
    author: String,
    reply_subject: String,
    in_reply_to: String,
    references_hdr: String,
    target_url: String,
    outbox_status: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerStderrLevel {
    AcpTrace,
    Error,
    Warn,
    Info,
    StageContext,
    Debug,
}

fn classify_worker_stderr_line(line: &str, log_turns: bool) -> (WorkerStderrLevel, &str) {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("ERROR ") {
        return (WorkerStderrLevel::Error, rest);
    }
    if let Some(rest) = trimmed.strip_prefix("WARN ") {
        return (WorkerStderrLevel::Warn, rest);
    }
    if let Some(rest) = trimmed.strip_prefix("DEBUG ") {
        // Level-only worker logs lose the tracing target. Keep the stage
        // and conversation mapping visible under the parent's usage filter.
        if rest.starts_with("stage_context {") {
            return (WorkerStderrLevel::StageContext, rest);
        }
        return (WorkerStderrLevel::Debug, rest);
    }
    if let Some(rest) = trimmed.strip_prefix("TRACE ") {
        if rest.starts_with("acp_event ") {
            return (WorkerStderrLevel::AcpTrace, rest);
        }
        return (WorkerStderrLevel::Debug, rest);
    }
    let body = trimmed.strip_prefix("INFO ").unwrap_or(line);
    if body.contains(" ERROR ") || body.starts_with("Error:") || body.contains("panicked") {
        (WorkerStderrLevel::Error, body)
    } else if body.contains(" WARN ") {
        (WorkerStderrLevel::Warn, body)
    } else if log_turns {
        (WorkerStderrLevel::Info, body)
    } else {
        (WorkerStderrLevel::Debug, body)
    }
}

/// Extracts `(tool_name, arguments, output_length)` updates only for
/// `AiRole::Tool` results produced since the most recent `AiRole::Assistant`
/// message, capturing penultimate-turn tool outputs even when a final-turn
/// `User` budget prompt follows them while avoiding `O(T^2)` re-scans.
fn extract_new_tool_output_updates(
    messages: &[crate::ai::AiMessage],
) -> Vec<(String, String, usize)> {
    let Some(last_assistant_idx) = messages
        .iter()
        .rposition(|m| m.role == crate::ai::AiRole::Assistant)
    else {
        return Vec::new();
    };
    let tail = &messages[last_assistant_idx + 1..];
    if !tail.iter().any(|m| m.role == crate::ai::AiRole::Tool) {
        return Vec::new();
    }
    let Some(calls) = messages[last_assistant_idx].tool_calls.as_ref() else {
        return Vec::new();
    };

    let tool_calls_map: std::collections::HashMap<&str, (&str, String)> = calls
        .iter()
        .map(|call| {
            (
                call.id.as_str(),
                (call.function_name.as_str(), call.arguments.to_string()),
            )
        })
        .collect();

    let mut updates = Vec::with_capacity(tail.len());
    for msg in tail {
        if msg.role == crate::ai::AiRole::Tool
            && let Some(ref tool_call_id) = msg.tool_call_id
            && let Some((tool_name, arguments)) = tool_calls_map.get(tool_call_id.as_str())
            && let Some(ref content) = msg.content
        {
            updates.push(((*tool_name).to_string(), arguments.clone(), content.len()));
        }
    }
    updates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::openai_common::OpenAiCompatError;
    use crate::ai::quota::QuotaManager;
    use crate::ai::{AiRequest, AiResponse, ProviderCapabilities};
    use crate::db::Database;
    use crate::settings::Settings;
    use async_trait::async_trait;
    use std::collections::HashSet;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tempfile::tempdir;

    #[test]
    fn terminal_worker_result_overrides_remaining_retries() {
        let mut output =
            json!({"error":"review failed","patches":[{"index":1,"status":"applied"}]});
        assert!(can_retry_worker_result(&output, 0, 3));
        assert!(!can_retry_worker_result(&output, 3, 3));
        output["terminal_non_completion"] = json!(true);
        assert!(!can_retry_worker_result(&output, 0, 3));
        output["terminal_non_completion"] = json!(false);
        assert!(can_retry_worker_result(&output, 0, 3));
    }

    #[test]
    fn review_label_reflects_the_models_that_answered_or_were_refused() {
        assert_eq!(review_model_label(&json!({}), "primary"), "primary");
        assert_eq!(
            review_model_label(&json!({"model_usage": {"fallback": {}}}), "primary"),
            "fallback"
        );
        assert_eq!(
            review_model_label(
                &json!({"model_usage": {"primary": {}, "fallback": {}, "(unattributed)": {}}}),
                "primary"
            ),
            "mixed:fallback+primary"
        );
    }

    #[test]
    fn interaction_ids_are_unique_with_the_same_timestamp() {
        let ids: HashSet<_> = (0..1_000)
            .map(|_| generate_interaction_id_at(1_234))
            .collect();

        assert_eq!(ids.len(), 1_000);
        assert!(ids.iter().all(|id| id.starts_with("rev_1234_")));
    }

    #[tokio::test]
    async fn reviewer_passes_project_to_baseline_registry() -> Result<()> {
        let dir = tempdir()?;
        run_git(dir.path(), &["init", "--quiet"])?;
        run_git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/contributor/renamed-tree.git",
            ],
        )?;
        let mut settings = Settings::new()?;
        settings.project.kind = Some(crate::project::ProjectId::Sashiko);
        settings.git.repository_path = dir.path().to_string_lossy().into_owned();
        settings.database.url = ":memory:".to_string();
        settings.ai.provider = "codex-cli".to_string();
        let db = Arc::new(Database::new(&settings.database).await?);
        let reviewer = Reviewer::new(db, settings).await;

        assert_eq!(
            reviewer.baseline_registry.mainline_ref().as_deref(),
            Some("origin/main")
        );
        Ok(())
    }

    fn run_git(repo: &Path, args: &[&str]) -> Result<String> {
        let output = crate::git_cmd::in_dir(repo).args(args).output()?;
        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    #[test]
    fn git_am_message_formats_epoch_timestamp() -> Result<()> {
        let message = git_am_message("Author", 0, "Subject", "diff")?;

        assert!(message.contains("Date: "));
        assert!(!message.contains("Date: \n"));
        Ok(())
    }

    #[test]
    fn git_am_message_rejects_out_of_range_timestamp() {
        let error = git_am_message("Author", i64::MAX, "Subject", "diff")
            .expect_err("out-of-range timestamp should fail");

        assert!(
            error
                .to_string()
                .contains("outside chrono's supported range")
        );
    }

    struct MockProvider;
    #[async_trait]
    impl AiProvider for MockProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            Ok(AiResponse {
                content: Some("<final_verdict>Mocked AI response</final_verdict>".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }
        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 1000,
            }
        }
    }

    struct FailingProvider;

    #[async_trait]
    impl AiProvider for FailingProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            Err(anyhow::anyhow!("fatal provider failure"))
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 1000,
            }
        }
    }

    struct RateLimitThenSuccessProvider {
        calls: AtomicUsize,
    }

    #[tokio::test]
    async fn test_prepare_baseline_applies_patch_id_and_series_prerequisites() -> Result<()> {
        let temp_dir = tempdir()?;
        let repo = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        run_git(&repo, &["init", "-q"])?;
        run_git(&repo, &["config", "user.name", "Test Author"])?;
        run_git(&repo, &["config", "user.email", "author@example.com"])?;

        let file = repo.join("value.txt");
        std::fs::write(&file, "one\n")?;
        run_git(&repo, &["add", "value.txt"])?;
        run_git(&repo, &["commit", "-q", "-m", "base"])?;
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"])?;

        std::fs::write(&file, "one\ntwo\n")?;
        run_git(&repo, &["commit", "-q", "-am", "prerequisite"])?;
        let prerequisite_diff = run_git(&repo, &["show", "--format=", "--patch", "HEAD"])?;
        let prerequisite_id = crate::prerequisites::calculate_git_patch_id(&prerequisite_diff)
            .await?
            .expect("prerequisite diff should have a stable patch ID");

        std::fs::write(&file, "one\ntwo changed\n")?;
        run_git(&repo, &["commit", "-q", "-am", "target"])?;
        let target_diff = run_git(&repo, &["show", "--format=", "--patch", "HEAD"])?;
        run_git(&repo, &["reset", "--hard", &base_sha])?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.git.repository_path = repo.to_string_lossy().into_owned();
        settings.review.worktree_dir = Some(
            temp_dir
                .path()
                .join("worktrees")
                .to_string_lossy()
                .into_owned(),
        );

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let thread_id = db.create_thread("root", "prerequisite", 1).await?;
        db.create_message(
            "prerequisite@example.com",
            thread_id,
            None,
            "Test Author <author@example.com>",
            "[PATCH] prerequisite",
            1_700_000_000,
            &prerequisite_diff,
            "",
            "",
            None,
            None,
        )
        .await?;
        let prerequisite_patchset_id = db
            .create_patchset(
                thread_id,
                Some("prerequisite@example.com"),
                "prerequisite@example.com",
                "[PATCH] prerequisite",
                "Test Author <author@example.com>",
                1_700_000_000,
                1,
                1,
                "",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.create_patch_with_git_patch_id(
            prerequisite_patchset_id,
            "prerequisite@example.com",
            1,
            &prerequisite_diff,
            Some(&prerequisite_id),
        )
        .await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(&repo, None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };
        let candidate = BaselineResolution::Commit(CommitId::parse(&base_sha).unwrap());
        let diffs = vec![(
            99,
            1,
            target_diff,
            "[PATCH] target".to_string(),
            "Test Author <author@example.com>".to_string(),
            1_700_000_001,
            "target@example.com".to_string(),
        )];

        let prerequisite_metadata = format!("prerequisite-patch-id: {prerequisite_id}");
        for metadata in [
            prerequisite_metadata.clone(),
            "Based-on: prerequisite@example.com".to_string(),
            "prerequisite-message-id: prerequisite@example.com".to_string(),
            "prerequisite-message-id: prerequisite@example.com\nBased-on: target@example.com"
                .to_string(),
            format!("{prerequisite_metadata}\nBased-on: prerequisite@example.com"),
            format!("{prerequisite_metadata}\nBased-on: target@example.com"),
            format!("{prerequisite_metadata}\nBased-on: malformed"),
            format!(
                "{prerequisite_metadata}\nprerequisite-message-id: target@example.com\nBased-on: target@example.com"
            ),
        ] {
            let (found, patch_commits, logs) = Reviewer::prepare_baseline_worktree(
                &ctx,
                99,
                std::slice::from_ref(&candidate),
                &diffs,
                Some("target@example.com"),
                Some(&metadata),
            )
            .await;
            let (_, worktree, review_baseline) = found.ok_or_else(|| {
                anyhow::anyhow!("baseline preparation failed for {metadata:?}: {logs}")
            })?;

            assert_eq!(
                run_git(
                    &worktree.path,
                    &["rev-parse", &format!("{review_baseline}^")]
                )?,
                base_sha
            );
            assert_eq!(patch_commits.len(), 1);
            let target_sha = patch_commits
                .get(&1)
                .expect("target patch commit should be recorded");
            assert_eq!(
                run_git(&worktree.path, &["rev-parse", &format!("{target_sha}^")])?,
                review_baseline
            );
            assert_eq!(
                std::fs::read_to_string(worktree.path.join("value.txt"))?,
                "one\ntwo changed\n"
            );
            assert!(logs.contains("Applied prerequisite"));
            worktree.remove().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_prepare_baseline_sha_fast_path_skips_worktree_checkout() -> Result<()> {
        let temp_dir = tempdir()?;
        let repo = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        run_git(&repo, &["init", "-q"])?;
        run_git(&repo, &["config", "user.name", "Test Author"])?;
        run_git(&repo, &["config", "user.email", "author@example.com"])?;

        std::fs::create_dir_all(repo.join("sub"))?;
        let file = repo.join("sub/value.c");
        std::fs::write(&file, "int target_sym(void) { return 1; }\n")?;
        run_git(&repo, &["add", "sub/value.c"])?;
        run_git(&repo, &["commit", "-q", "-m", "base"])?;
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"])?;

        std::fs::write(&file, "int target_sym(void) { return 2; }\n")?;
        run_git(&repo, &["commit", "-q", "-am", "patch1"])?;
        let patch_sha = run_git(&repo, &["rev-parse", "HEAD"])?;
        let patch_diff = run_git(&repo, &["show", "--format=", "--patch", "HEAD"])?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.git.repository_path = repo.to_string_lossy().into_owned();
        settings.review.worktree_dir = Some(
            temp_dir
                .path()
                .join("worktrees")
                .to_string_lossy()
                .into_owned(),
        );
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db,
            settings,
            baseline_registry: Arc::new(BaselineRegistry::new(&repo, None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        let candidate = BaselineResolution::Commit(CommitId::parse(&base_sha).unwrap());
        let diffs = vec![(
            1,
            1,
            patch_diff,
            "patch1".to_string(),
            "Test Author <author@example.com>".to_string(),
            1_700_000_000,
            patch_sha.clone(),
        )];

        let (found, patch_commits, _logs) =
            Reviewer::prepare_baseline_worktree(&ctx, 1, &[candidate], &diffs, None, None).await;
        let (_, worktree, _) = found.expect("SHA fast-path baseline should succeed");
        assert_eq!(patch_commits.get(&1), Some(&patch_sha));
        assert!(
            !worktree.path.join("sub/value.c").exists(),
            "SHA fast-path worktree should not check out repository files"
        );

        let mut toolbox = crate::toolbox::ToolBox::new(worktree.path.clone());
        toolbox.set_virtual_head(patch_sha.clone());
        for (name, args, expected) in [
            (
                "git_read_files",
                json!({"revision": "HEAD", "files": [{"path": "sub/value.c"}]}),
                "return 2",
            ),
            (
                "git_grep",
                json!({"revision": "HEAD", "pattern": "target_sym", "path": "sub/"}),
                "target_sym",
            ),
            (
                "git_blame",
                json!({"revision": "HEAD", "path": "sub/value.c"}),
                "Test Author",
            ),
            (
                "git_diff",
                json!({"base_revision": base_sha, "target_revision": "HEAD", "paths": ["sub/value.c"]}),
                "+int target_sym(void) { return 2; }",
            ),
            ("git_show", json!({"object": "HEAD"}), "patch1"),
            (
                "git_ls",
                json!({"revision": "HEAD", "path": "sub"}),
                "value.c",
            ),
            (
                "git_find_files",
                json!({"revision": "HEAD", "pattern": "*.c"}),
                "sub/value.c",
            ),
            (
                "git_log",
                json!({"range": format!("{base_sha}..HEAD"), "paths": ["sub/value.c"]}),
                "patch1",
            ),
        ] {
            let res = toolbox
                .call(name, args)
                .await
                .unwrap_or_else(|e| panic!("{name} failed without checkout: {e:#}"));
            let text = res
                .as_str()
                .unwrap_or_else(|| panic!("{name} expected string output, got: {res}"));
            assert!(
                !text.contains("ERROR:") && !text.starts_with("Error:"),
                "{name} returned error output without checkout: {text}"
            );
            assert!(
                text.contains(expected),
                "{name} output missing {expected:?} without checkout: {text}"
            );
        }

        worktree.remove().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_prepare_baseline_fetches_base_commit_from_maintainer_tree() -> Result<()> {
        let temp_dir = tempdir()?;

        // A maintainer tree holding the base-commit the series was built on.
        let maintainer = temp_dir.path().join("maintainer");
        std::fs::create_dir_all(&maintainer)?;
        run_git(&maintainer, &["init", "-q"])?;
        run_git(&maintainer, &["config", "user.name", "Test Author"])?;
        run_git(&maintainer, &["config", "user.email", "author@example.com"])?;
        let file = maintainer.join("value.txt");
        std::fs::write(&file, "one\n")?;
        run_git(&maintainer, &["add", "value.txt"])?;
        run_git(&maintainer, &["commit", "-q", "-m", "maintainer base"])?;
        let base_sha = run_git(&maintainer, &["rev-parse", "HEAD"])?;
        std::fs::write(&file, "one\ntwo\n")?;
        run_git(&maintainer, &["commit", "-q", "-am", "target"])?;
        let target_diff = run_git(&maintainer, &["show", "--format=", "--patch", "HEAD"])?;
        run_git(&maintainer, &["reset", "--hard", "-q", &base_sha])?;

        // The tree has moved on since, so its tip is not the base-commit:
        // reviewing the series there would not be what the maintainer built.
        std::fs::write(maintainer.join("later.txt"), "later work\n")?;
        run_git(&maintainer, &["add", "later.txt"])?;
        run_git(&maintainer, &["commit", "-q", "-m", "later work"])?;

        // The review repository knows nothing of that tree yet.
        let repo = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        run_git(&repo, &["init", "-q"])?;
        run_git(&repo, &["config", "user.name", "Test Author"])?;
        run_git(&repo, &["config", "user.email", "author@example.com"])?;
        std::fs::write(repo.join("unrelated.txt"), "mainline\n")?;
        run_git(&repo, &["add", "unrelated.txt"])?;
        run_git(&repo, &["commit", "-q", "-m", "mainline"])?;
        assert!(get_commit_hash(&repo, &base_sha).await.is_err());

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.git.repository_path = repo.to_string_lossy().into_owned();
        settings.review.worktree_dir = Some(
            temp_dir
                .path()
                .join("worktrees")
                .to_string_lossy()
                .into_owned(),
        );

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(&repo, None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        // A decoy tree that is unreachable, and one that shares the local
        // remote name of the real tree: neither may hide the base-commit.
        let decoy = temp_dir.path().join("decoy");
        std::fs::create_dir_all(&decoy)?;
        run_git(&decoy, &["init", "-q"])?;

        // The subsystem heuristic offers the maintainer trees alongside the
        // explicit base-commit taken from the series.
        let candidates = vec![
            BaselineResolution::Commit(CommitId::parse(&base_sha).unwrap()),
            BaselineResolution::RemoteTarget {
                url: temp_dir.path().join("gone").to_string_lossy().into_owned(),
                name: "gone".to_string(),
                branch: None,
            },
            BaselineResolution::RemoteTarget {
                url: decoy.to_string_lossy().into_owned(),
                name: "linux".to_string(),
                branch: None,
            },
            BaselineResolution::RemoteTarget {
                url: maintainer.to_string_lossy().into_owned(),
                name: "linux".to_string(),
                branch: Some("main".to_string()),
            },
        ];
        let diffs = vec![(
            99,
            1,
            target_diff,
            "[PATCH] target".to_string(),
            "Test Author <author@example.com>".to_string(),
            1_700_000_001,
            "target@example.com".to_string(),
        )];

        let (found, _patch_commits, logs) =
            Reviewer::prepare_baseline_worktree(&ctx, 99, &candidates, &diffs, None, None).await;
        let (_, worktree, review_baseline) =
            found.ok_or_else(|| anyhow::anyhow!("baseline preparation failed: {logs}"))?;

        // The series is reviewed on the exact base the maintainer used,
        // not on the tip of the tree it came from.
        assert_eq!(review_baseline, base_sha);
        assert!(!worktree.path.join("later.txt").exists());
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("value.txt"))?,
            "one\ntwo\n"
        );
        worktree.remove().await?;
        Ok(())
    }

    #[async_trait]
    impl AiProvider for RateLimitThenSuccessProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let retry_after = std::time::Duration::from_millis(1);
                return Err(OpenAiCompatError::RateLimitExceeded(retry_after).into());
            }

            Ok(AiResponse {
                content: Some("Recovered after rate limit".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 1000,
            }
        }
    }

    async fn run_single_ai_request_mock(
        mock_script: &str,
        provider: Arc<dyn AiProvider>,
    ) -> Result<Value> {
        let temp_dir = tempdir()?;
        let bin_path = temp_dir.path().join("mock_review");

        crate::test_support::write_executable_script(&bin_path, mock_script);

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.timeout_seconds = 5;

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let quota_manager = Arc::new(QuotaManager::new());

        let thread_id = db.create_thread("msg_id_1", "Subject", 1000).await?;
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id_1", "Subject", "Author", 1000, 1, 1, "", "", None, 1,
                None, false, None, None,
            )
            .await?
            .expect("Failed to create patchset");
        let p_id = db
            .create_patch(ps_id, "msg_id_p1", 1, "diff --git a/foo.c b/foo.c\n+int x;")
            .await?;
        let review_id = db
            .create_review(ps_id, Some(p_id), "mock", "mock", None, None)
            .await?;

        run_review_tool_with_cmd(
            Command::new(&bin_path),
            ps_id,
            &json!({}),
            &settings,
            db,
            "HEAD",
            Some(1),
            None,
            quota_manager,
            review_id,
            None,
            provider,
            Arc::new(Semaphore::new(56)),
        )
        .await
    }

    #[tokio::test]
    async fn test_run_review_tool_concurrency() -> Result<()> {
        let temp_dir = tempdir()?;
        let bin_path = temp_dir.path().join("mock_review");

        // Create a mock "review" binary that:
        // 1. Reads initial JSON from stdin.
        // 2. Spams 1000 lines of logs to STDOUT.
        // 3. Sends an 'ai_request' JSON to STDOUT.
        // 4. Reads 'ai_response' from stdin.
        // 5. Prints final result JSON to STDOUT.
        let mock_script = r#"#!/bin/bash
# 1. Read input
read -r input

# 2. Spam logs
for i in {1..1000}; do
    echo "LOG LINE $i - This is a long log line to fill up buffers and test if the parent drains stdout correctly while waiting for AI response."
done

# 3. Send AI request
echo '{"type": "ai_request", "payload": {"messages": [{"role": "user", "content": "hello"}], "temperature": 0.5}}'

# 4. Wait for AI response
read -r ai_response

# 5. Send final result
echo '{"patchset_id": 1, "patches": [{"index": 1, "status": "applied"}]}'
"#;

        crate::test_support::write_executable_script(&bin_path, mock_script);

        // Setup Sashiko dependencies
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();

        let _db = Arc::new(Database::new(&settings.database).await?);
        let _quota_manager = Arc::new(QuotaManager::new());
        let provider = Arc::new(MockProvider);
        // We manually spawn the mock and run the same loop as run_review_tool
        let mut cmd = Command::new(&bin_path);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();

        let interaction = async {
            // 1. Send input
            stdin.write_all(b"{}\n").await?;
            stdin.flush().await?;

            let mut reader = BufReader::new(stdout).lines();
            let mut final_result = None;

            while let Ok(Some(line)) = reader.next_line().await {
                if let Ok(json_msg) = serde_json::from_str::<Value>(&line) {
                    if json_msg["type"] == "ai_request" {
                        // Concurrency check: We are here, the child already sent 1000 log lines.
                        // If the parent didn't drain them, the child would be blocked on write
                        // and we would never receive this ai_request.

                        let resp = provider
                            .generate_content(AiRequest {
                                system: None,
                                messages: vec![],
                                tools: None,
                                temperature: None,
                                response_format: None,
                                context_tag: None,
                                reasoning_effort: None,
                                conversation_id: None,
                            })
                            .await?;

                        let reply = json!({ "type": "ai_response", "payload": resp });
                        let mut reply_str = serde_json::to_string(&reply)?;
                        reply_str.push('\n');
                        stdin.write_all(reply_str.as_bytes()).await?;
                        stdin.flush().await?;
                    } else if json_msg.get("patchset_id").is_some() {
                        final_result = Some(json_msg);
                        break;
                    }
                } else {
                    // This is where logs are drained
                    // println!("Log: {}", line);
                }
            }
            Ok::<Option<Value>, anyhow::Error>(final_result)
        };

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), interaction).await??;

        assert!(result.is_some());
        assert_eq!(result.unwrap()["patchset_id"], 1);

        child.wait().await?;
        Ok(())
    }

    /// Records every request it is asked to forget.
    struct ForgetRecorder {
        forgotten: std::sync::Mutex<Vec<AiRequest>>,
    }

    #[async_trait]
    impl AiProvider for ForgetRecorder {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            unreachable!("the worker in this test only forgets")
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "forget-recorder".to_string(),
                context_window_size: 1000,
            }
        }

        async fn forget(&self, request: &AiRequest) {
            self.forgotten.lock().unwrap().push(request.clone());
        }
    }

    #[tokio::test]
    async fn test_run_review_tool_passes_a_worker_forget_to_the_provider() -> Result<()> {
        // A worker's cache is the daemon's, on the far side of the stdio
        // link, so a forget from the worker's session runner must cross it.
        // The line is built by the same function the worker uses.
        let request = AiRequest {
            system: None,
            messages: vec![crate::ai::AiMessage {
                role: crate::ai::AiRole::User,
                content: Some("hello".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            tools: None,
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        };
        let line = serde_json::to_string(&crate::ai::forget_envelope(&request))?;
        let mock_script = format!(
            r#"#!/bin/bash
read -r input
echo '{line}'
echo '{{"patchset_id":1,"patches":[{{"index":1,"status":"done"}}]}}'
"#
        );

        let provider = Arc::new(ForgetRecorder {
            forgotten: std::sync::Mutex::new(Vec::new()),
        });
        let result = run_single_ai_request_mock(&mock_script, provider.clone()).await?;

        assert_eq!(result["patches"][0]["status"], "done");
        let forgotten = provider.forgotten.lock().unwrap();
        assert_eq!(forgotten.len(), 1, "the daemon did not pass the forget on");
        assert_eq!(forgotten[0].messages[0].content.as_deref(), Some("hello"));
        Ok(())
    }

    #[tokio::test]
    async fn test_run_review_tool_sends_typed_fatal_error_payload() -> Result<()> {
        let mock_script = r#"#!/bin/bash
read -r input
echo '{"type":"ai_request","payload":{"messages":[{"role":"user","content":"hello"}]}}'
read -r ai_response
if [[ "$ai_response" == *'"type":"error"'* && "$ai_response" == *'"message":"fatal provider failure"'* && "$ai_response" == *'"class":"fatal"'* ]]; then
    echo '{"patchset_id":1,"patches":[{"index":1,"status":"typed_fatal"}]}'
else
    echo '{"patchset_id":1,"patches":[{"index":1,"status":"unexpected"}]}'
fi
"#;

        let result = run_single_ai_request_mock(mock_script, Arc::new(FailingProvider)).await?;

        assert_eq!(result["patches"][0]["status"], "typed_fatal");
        Ok(())
    }

    #[tokio::test]
    async fn test_run_review_tool_timeout_reaps_stuck_child() -> Result<()> {
        let temp_dir = tempdir()?;
        let bin_path = temp_dir.path().join("mock_review");
        let mock_script = r#"#!/bin/bash
read -r input
sleep 30
"#;

        crate::test_support::write_executable_script(&bin_path, mock_script);

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.timeout_seconds = 1;

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let quota_manager = Arc::new(QuotaManager::new());
        let provider = Arc::new(MockProvider);

        let thread_id = db.create_thread("msg_id", "Subject", 1000).await?;
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id", "Subject", "Author", 1000, 1, 1, "", "", None, 1, None,
                false, None, None,
            )
            .await?
            .expect("Failed to create patchset");
        let p_id = db
            .create_patch(ps_id, "msg_id_p1", 1, "diff --git a/a b/a\n")
            .await?;
        let review_id = db
            .create_review(ps_id, Some(p_id), "mock", "mock", None, None)
            .await?;

        let completed = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            run_review_tool_with_cmd(
                Command::new(&bin_path),
                ps_id,
                &json!({}),
                &settings,
                db,
                "HEAD",
                Some(1),
                None,
                quota_manager,
                review_id,
                None,
                provider,
                Arc::new(Semaphore::new(56)),
            ),
        )
        .await;

        assert!(
            completed.is_ok(),
            "run_review_tool should kill/reap a timed-out child promptly"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_terminate_worker_child_sigterm_grace_and_sigkill_escalation() -> Result<()> {
        let dir = tempdir()?;

        // 1. Child that traps SIGTERM runs cleanup and exits within the grace window.
        let ready = dir.path().join("ready");
        let trapped = dir.path().join("trapped");
        let grace_bin = dir.path().join("trap_term");
        crate::test_support::write_executable_script(
            &grace_bin,
            &format!(
                "#!/bin/sh\npid=\ntrap 'kill $pid 2>/dev/null || true; : > {}; exit 0' TERM\n/bin/sleep 30 & pid=$!\n: > {}\nwait\n",
                trapped.display(),
                ready.display()
            ),
        );
        let mut grace_cmd = Command::new(&grace_bin);
        grace_cmd.process_group(0).kill_on_drop(true);
        let mut child = grace_cmd.spawn()?;
        let mut child_group = crate::ai::cli_common::GroupGuard::new(
            child.id().and_then(|id| i32::try_from(id).ok()),
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !ready.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "child did not reach ready state");
        terminate_worker_child(&mut child, &mut child_group).await;
        assert!(trapped.exists(), "SIGTERM trap cleanup did not run");
        let status = child
            .try_wait()?
            .expect("SIGTERM-trapping child should be reaped");
        assert!(
            status.success(),
            "SIGTERM-trapping child should exit with status 0, got {status}"
        );

        // 2. Child that ignores SIGTERM is escalated to SIGKILL after the 2s grace window.
        let ready_ign = dir.path().join("ready_ign");
        let ign_bin = dir.path().join("ignore_term");
        crate::test_support::write_executable_script(
            &ign_bin,
            &format!(
                "#!/bin/sh\ntrap '' TERM\n: > {}\nwhile :; do /bin/sleep 1; done\n",
                ready_ign.display()
            ),
        );
        let mut ign_cmd = Command::new(&ign_bin);
        ign_cmd.process_group(0).kill_on_drop(true);
        let mut ign_child = ign_cmd.spawn()?;
        let mut ign_group = crate::ai::cli_common::GroupGuard::new(
            ign_child.id().and_then(|id| i32::try_from(id).ok()),
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !ready_ign.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            ready_ign.exists(),
            "ignoring child did not reach ready state"
        );
        let started = tokio::time::Instant::now();
        terminate_worker_child(&mut ign_child, &mut ign_group).await;
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(1800),
            "SIGKILL escalation fired before grace window elapsed"
        );
        assert!(
            ign_child.try_wait()?.is_some(),
            "ignoring child was not reaped after SIGKILL escalation"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_review_tool_shutdown_token_uses_sigterm() -> Result<()> {
        let dir = tempdir()?;
        let ready = dir.path().join("ready");
        let trapped = dir.path().join("trapped");
        let bin_path = dir.path().join("mock_worker");
        crate::test_support::write_executable_script(
            &bin_path,
            &format!(
                "#!/bin/sh\npid=\ntrap 'kill $pid 2>/dev/null || true; : > {}; exit 0' TERM\nread -r _input\n/bin/sleep 30 & pid=$!\n: > {}\nwait\n",
                trapped.display(),
                ready.display()
            ),
        );

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.timeout_seconds = 30;
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let thread_id = db.create_thread("msg_sd", "Subject", 1000).await?;
        db.create_message(
            "msg_sd_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_sd", "Subject", "Author", 1000, 1, 1, "", "", None, 1, None,
                false, None, None,
            )
            .await?
            .expect("patchset");
        let p_id = db
            .create_patch(ps_id, "msg_sd_p1", 1, "diff --git a/a b/a\n")
            .await?;
        let review_id = db
            .create_review(ps_id, Some(p_id), "mock", "mock", None, None)
            .await?;

        let stopping = CancellationToken::new();
        let stopping_trigger = stopping.clone();
        let ready_wait = ready.clone();
        let ready_handle = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while !ready_wait.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                ready_wait.exists(),
                "worker script did not reach ready state before timeout"
            );
            stopping_trigger.cancel();
        });

        let payload = json!({});
        let overrides = WorkerSubprocessOverrides::default();
        let (run_res, ready_res) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(4),
                run_review_tool_with_cmd_and_overrides(
                    Command::new(&bin_path),
                    ps_id,
                    &payload,
                    &settings,
                    db,
                    "HEAD",
                    Some(1),
                    None,
                    Arc::new(QuotaManager::new()),
                    review_id,
                    None,
                    Arc::new(MockProvider),
                    Arc::new(Semaphore::new(4)),
                    &overrides,
                    stopping,
                ),
            ),
            ready_handle
        );
        ready_res.expect("worker readiness task failed");
        let err = run_res?.unwrap_err();
        assert!(
            err.downcast_ref::<WorkerShuttingDown>().is_some(),
            "expected WorkerShuttingDown, got: {err:#}"
        );
        assert!(
            trapped.exists(),
            "shutdown token should terminate worker via SIGTERM trap"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_reviewer_shutdown_waits_for_active_worker_guard() -> Result<()> {
        let repo_dir = tempdir()?;
        run_git(repo_dir.path(), &["init", "--quiet"])?;
        let mut settings = Settings::from_file(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Settings.toml"),
        )?;
        settings.database.url = ":memory:".to_string();
        settings.git.repository_path = repo_dir.path().to_string_lossy().into_owned();
        settings.ai.provider = "codex-cli".into();
        settings.ai.response_cache = false;
        settings.ai.resume = false;
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let reviewer = Reviewer::new(db, settings).await;

        let worker_stopping = reviewer.worker_stopping.clone();
        let stopping = reviewer.stopping.clone();
        let guard = reviewer.active_workers.enter();

        let shutdown_task = tokio::spawn(async move {
            reviewer.shutdown().await;
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            worker_stopping.cancelled(),
        )
        .await
        .expect("worker_stopping should cancel immediately");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !stopping.is_cancelled(),
            "stopping must wait while an ActiveWorkerGuard is held"
        );
        assert!(
            !shutdown_task.is_finished(),
            "shutdown must not complete while an ActiveWorkerGuard is held"
        );

        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(2), stopping.cancelled())
            .await
            .expect("stopping should cancel once ActiveWorkerGuard drops");
        tokio::time::timeout(std::time::Duration::from_secs(2), shutdown_task).await??;

        // Also verify wait_idle returns when the timeout expires with a held guard.
        let tracker = ActiveWorkerTracker::default();
        let held = tracker.enter();
        let started = tokio::time::Instant::now();
        tracker
            .wait_idle(std::time::Duration::from_millis(50))
            .await;
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(40),
            "wait_idle returned before timeout elapsed"
        );
        drop(held);
        let fast = tokio::time::Instant::now();
        tracker.wait_idle(std::time::Duration::from_secs(2)).await;
        assert!(
            fast.elapsed() < std::time::Duration::from_millis(500),
            "wait_idle should return immediately once idle"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_run_review_tool_retries_rate_limits_without_child_error() -> Result<()> {
        let mock_script = r#"#!/bin/bash
read -r input
echo '{"type":"ai_request","payload":{"messages":[{"role":"user","content":"hello"}]}}'
read -r ai_response
if [[ "$ai_response" == *'"type":"error"'* ]]; then
    echo '{"patchset_id":1,"patches":[{"index":1,"status":"error_written"}]}'
else
    echo '{"patchset_id":1,"patches":[{"index":1,"status":"applied"}]}'
fi
"#;
        let provider = Arc::new(RateLimitThenSuccessProvider {
            calls: AtomicUsize::new(0),
        });
        let provider_for_tool: Arc<dyn AiProvider> = provider.clone();

        let result = run_single_ai_request_mock(mock_script, provider_for_tool).await?;

        assert_eq!(result["patches"][0]["status"], "applied");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// Runs git in a test directory and fails the test if it fails.
    fn git_in(dir: &Path, args: &[&str]) {
        let out = crate::git_cmd::in_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {:?}", args, out);
    }

    /// A review repository with two remotes: "origin", mainline, whose
    /// history is old -> tip, and "stale", whose HEAD is still at old.
    /// Between old and tip, mainline rewrites mainline.txt and leaves
    /// shared.txt alone.
    fn stale_head_fixture(root: &Path) -> PathBuf {
        let upstream = root.join("linux.git");
        std::fs::create_dir_all(&upstream).unwrap();
        git_in(&upstream, &["init", "--quiet", "--initial-branch=master"]);
        git_in(&upstream, &["config", "user.email", "test@example.com"]);
        git_in(&upstream, &["config", "user.name", "Test User"]);
        std::fs::write(upstream.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(upstream.join("mainline.txt"), "old\n").unwrap();
        git_in(&upstream, &["add", "shared.txt", "mainline.txt"]);
        git_in(&upstream, &["commit", "--quiet", "-m", "old"]);
        git_in(&upstream, &["branch", "stale-master"]);
        std::fs::write(upstream.join("mainline.txt"), "new\n").unwrap();
        git_in(&upstream, &["commit", "--quiet", "--all", "-m", "tip"]);

        let stale = root.join("stale.git");
        let stale_str = stale.to_str().unwrap();
        git_in(
            root,
            &[
                "clone",
                "--quiet",
                "--bare",
                "--branch=stale-master",
                upstream.to_str().unwrap(),
                stale_str,
            ],
        );

        let repo = root.join("review");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "--quiet"]);
        git_in(
            &repo,
            &["remote", "add", "origin", upstream.to_str().unwrap()],
        );
        git_in(&repo, &["remote", "add", "stale", stale_str]);
        for remote in ["origin", "stale"] {
            git_in(&repo, &["fetch", "--quiet", remote]);
            git_in(&repo, &["remote", "set-head", remote, "--auto"]);
        }
        repo
    }

    async fn stale_head_context(root: &Path, repo: &Path) -> Result<ReviewContext> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.git.repository_path = repo.to_str().unwrap().to_string();
        settings.review.worktree_dir = Some(root.join("worktrees").to_str().unwrap().to_string());
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        Ok(ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db,
            settings,
            baseline_registry: Arc::new(BaselineRegistry::new(repo, None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        })
    }

    fn stale_head_candidates(repo: &Path) -> Vec<BaselineResolution> {
        let url = |name: &str| {
            repo.parent()
                .unwrap()
                .join(name)
                .to_str()
                .unwrap()
                .to_string()
        };
        vec![
            BaselineResolution::RemoteTarget {
                url: url("stale.git"),
                name: "stale".to_string(),
                branch: None,
            },
            BaselineResolution::RemoteTarget {
                url: url("linux.git"),
                name: "origin".to_string(),
                branch: Some("master".to_string()),
            },
        ]
    }

    fn one_patch(diff: &str) -> Vec<(i64, i64, String, String, String, i64, String)> {
        vec![(
            1,
            1,
            diff.to_string(),
            "[PATCH] test".to_string(),
            "Test User <test@example.com>".to_string(),
            1_000_000_000,
            "msg@example.com".to_string(),
        )]
    }

    fn attempt_statuses(logs_json: &str) -> Vec<(String, String)> {
        let logs: Vec<Value> = serde_json::from_str(logs_json).unwrap();
        logs.iter()
            .map(|a| {
                let name = a["baseline"].as_str().unwrap();
                let name = name.split(' ').next().unwrap().to_string();
                (name, a["status"].as_str().unwrap().to_string())
            })
            .collect()
    }

    async fn assert_baseline_failure_log(
        ctx: &ReviewContext,
        diff: &str,
        expected_message: &str,
    ) -> Result<()> {
        let mut patches = one_patch(diff);
        patches[0].3 =
            "[PATCH] test https://test-user:test-password@example.com/?key=stdout-secret"
                .to_string();

        let (chosen, patch_commits, logs) = Reviewer::prepare_baseline_worktree(
            ctx,
            1,
            &[BaselineResolution::LocalRef("origin/master".to_string())],
            &patches,
            None,
            None,
        )
        .await;

        assert!(chosen.is_none());
        assert!(patch_commits.is_empty());
        let attempts: Vec<Value> = serde_json::from_str(&logs)?;
        let baseline = run_git(
            Path::new(&ctx.settings.git.repository_path),
            &["rev-parse", "origin/master"],
        )?;
        assert_eq!(
            attempts,
            vec![json!({
                "baseline": format!("origin/master ({baseline})"),
                "status": "Failed",
                "log": format!(
                    "Trying baseline: origin/master ({baseline})\n\
                     Patch application error: {expected_message}\n\
                     Patch 1/1 (ID: 1) failed to apply.\n\
                     Application failed.\n"
                ),
            })]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_prepare_baseline_stale_head_and_error_classification() -> Result<()> {
        let root = tempdir()?;
        let repo = stale_head_fixture(root.path());
        let ctx = stale_head_context(root.path(), &repo).await?;
        let candidates = stale_head_candidates(&repo);

        // 1. Classified git-am errors log only the sanitized category message.
        let missing_diff = "diff --git a/missing-token=stderr-secret.txt b/missing-token=stderr-secret.txt\n\
                            --- a/missing-token=stderr-secret.txt\n\
                            +++ b/missing-token=stderr-secret.txt\n\
                            @@ -1 +1 @@\n-old\n+new\n";
        assert_baseline_failure_log(
            &ctx,
            missing_diff,
            "A required file is missing from the index.",
        )
        .await?;

        // 2. A merged default HEAD (stale/HEAD) is deferred behind mainline (origin/master).
        let shared_diff = "diff --git a/shared.txt b/shared.txt\n\
                           --- a/shared.txt\n\
                           +++ b/shared.txt\n\
                           @@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n";
        let (chosen, _, logs) = Reviewer::prepare_baseline_worktree(
            &ctx,
            1,
            &candidates,
            &one_patch(shared_diff),
            None,
            None,
        )
        .await;
        let (_, worktree, _) = chosen.expect("mainline should apply");
        assert_eq!(
            attempt_statuses(&logs),
            vec![
                ("stale/HEAD".to_string(), "Skipped".to_string()),
                ("origin/master".to_string(), "Applied".to_string()),
            ]
        );
        worktree.remove().await?;

        // 3. A series that applies only to the merged default HEAD is still tried last.
        let stale_only_diff = "diff --git a/mainline.txt b/mainline.txt\n\
                               --- a/mainline.txt\n\
                               +++ b/mainline.txt\n\
                               @@ -1 +1 @@\n-old\n+older\n";
        let (chosen, _, logs) = Reviewer::prepare_baseline_worktree(
            &ctx,
            1,
            &candidates,
            &one_patch(stale_only_diff),
            None,
            None,
        )
        .await;
        let (_, worktree, _) = chosen.expect("the merged HEAD should apply");
        assert_eq!(
            attempt_statuses(&logs),
            vec![
                ("stale/HEAD".to_string(), "Skipped".to_string()),
                ("origin/master".to_string(), "Failed".to_string()),
                ("stale/HEAD".to_string(), "Applied".to_string()),
            ]
        );
        let attempts: Vec<Value> = serde_json::from_str(&logs)?;
        let failed_log = attempts[1]["log"].as_str().unwrap();
        assert!(
            failed_log.contains("Patch application error: Patch context does not match.\n"),
            "{failed_log}"
        );
        assert!(!failed_log.contains("mainline.txt"));
        assert!(!failed_log.contains("git am failed"));
        let applied_log = attempts[2]["log"].as_str().unwrap();
        assert!(applied_log.ends_with("Application successful.\n"));
        assert!(!applied_log.contains("Patch application error:"));
        worktree.remove().await?;

        // 4. Unrecognized git-am hook failures do not leak private stdout/stderr.
        let hook = repo.join(".git/hooks/applypatch-msg");
        crate::test_support::write_executable_script(
            &hook,
            "#!/bin/sh\nprintf '%s\\n' 'private stdout'\n\
             printf '%s\\n' 'private stderr <script>example</script>' >&2\nexit 1\n",
        );
        let tip_diff = "diff --git a/mainline.txt b/mainline.txt\n\
                        --- a/mainline.txt\n\
                        +++ b/mainline.txt\n\
                        @@ -1 +1 @@\n-new\n+newer\n";
        assert_baseline_failure_log(&ctx, tip_diff, "Unrecognized patch application failure.").await
    }

    const CLEAN_DIFF: &str = "diff --git a/f.c b/f.c\nindex 1111111..2222222 100644\n--- a/f.c\n+++ b/f.c\n@@ -1 +1 @@\n-a\n+\tb\n";
    const CLEAN_PATCH_ID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn reuse_test_ctx(settings: &Settings, db: &Arc<Database>) -> ReviewContext {
        ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(56)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None).unwrap()),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        }
    }

    /// One single-patch series carrying `diff` under `git_patch_id`.
    async fn reuse_test_series(
        db: &Database,
        tag: &str,
        diff: &str,
        git_patch_id: &str,
    ) -> Result<(i64, i64)> {
        let msg_id = format!("<{tag}@example.org>");
        let thread_id = db.create_thread(&msg_id, tag, 1000).await?;
        db.create_message(
            &msg_id, thread_id, None, "Author", tag, 1000, "Body", "", "", None, None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id, None, &msg_id, tag, "Author", 1000, 1, 1, "", "", None, 1, None, false,
                None, None,
            )
            .await?
            .expect("patchset created");
        let patch_id = db
            .create_patch_with_git_patch_id(ps_id, &msg_id, 1, diff, Some(git_patch_id))
            .await?;
        Ok((ps_id, patch_id))
    }

    /// A finished review with no findings, on the given model and prompts,
    /// recorded as having run on `baseline`.
    async fn reuse_test_clean_review(
        db: &Database,
        ps_id: i64,
        patch_id: i64,
        model: &str,
        prompts_hash: &str,
        baseline: &str,
    ) -> Result<i64> {
        let review_id = db
            .create_review(
                ps_id,
                Some(patch_id),
                "mock",
                model,
                None,
                Some(prompts_hash),
            )
            .await?;
        db.complete_review(review_id, "Reviewed", "done", None, None, None, None)
            .await?;
        db.set_review_baseline_commit(review_id, baseline).await?;
        Ok(review_id)
    }

    /// With skip_unchanged_clean on, a patch identical to one already
    /// reviewed clean gets a Skipped review pointing at that review and no
    /// model run.
    #[tokio::test]
    async fn test_unchanged_clean_patch_inherits_prior_review() -> Result<()> {
        let temp_dir = tempdir()?;
        let policy_path = temp_dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            mute_all = false

            [defaults.patchwork]
            enabled = true
            api_url = "https://patchwork.example.org/api/1.3"
            "#,
        )?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.skip_unchanged_clean = true;
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let ctx = reuse_test_ctx(&settings, &db);
        let payload = json!({
            "message_id": "<v2@example.org>",
            "patches": [{ "index": 1, "message_id": "<v2@example.org>" }],
        });

        let (v1_ps, v1_patch) = reuse_test_series(&db, "v1", CLEAN_DIFF, CLEAN_PATCH_ID).await?;
        let prior = reuse_test_clean_review(
            &db,
            v1_ps,
            v1_patch,
            &settings.ai.model,
            "prompts-a",
            "base-1",
        )
        .await?;

        // v2 is a rebase of v1: the index line changed, nothing else did.
        let v2_diff = CLEAN_DIFF.replace("1111111..2222222", "3333333..4444444");
        let (v2_ps, v2_patch) = reuse_test_series(&db, "v2", &v2_diff, CLEAN_PATCH_ID).await?;

        let before = crate::metrics::get_reviews_skipped_unchanged();
        let result = Reviewer::process_patch_review(
            &ctx,
            v2_ps,
            v2_patch,
            1,
            "base-2",
            None,
            &payload,
            None,
            Some("prompts-a"),
            None,
            &v2_diff,
            None,
        )
        .await?;
        assert!(matches!(result, PatchResult::Success));
        assert_eq!(crate::metrics::get_reviews_skipped_unchanged(), before + 1);

        let mut rows = db
            .conn
            .query(
                "SELECT status, result_description, inherited_from_review_id, baseline_commit
                 FROM reviews WHERE patch_id = ?",
                libsql::params![v2_patch],
            )
            .await?;
        let row = rows
            .next()
            .await?
            .expect("a review row for the skipped patch");
        assert_eq!(row.get::<String>(0)?, "Skipped");
        let description: String = row.get(1)?;
        assert!(
            description.contains(&format!("review {prior}")),
            "{description}"
        );
        assert!(description.contains("v1"), "{description}");
        assert_eq!(row.get::<i64>(2)?, prior);
        assert_eq!(row.get::<String>(3)?, "base-2");
        assert!(rows.next().await?.is_none(), "exactly one review row");

        // A retry of the series reaches the patch again and adds nothing.
        let again = Reviewer::process_patch_review(
            &ctx,
            v2_ps,
            v2_patch,
            1,
            "base-2",
            None,
            &payload,
            None,
            Some("prompts-a"),
            None,
            &v2_diff,
            None,
        )
        .await?;
        assert!(matches!(again, PatchResult::Success));
        let mut count = db
            .conn
            .query(
                "SELECT COUNT(*) FROM reviews WHERE patch_id = ?",
                libsql::params![v2_patch],
            )
            .await?;
        assert_eq!(count.next().await?.unwrap().get::<i64>(0)?, 1);

        // Patchwork shows the inherited verdict as a check of its own, and
        // the retry did not queue a second one. No mail was queued.
        let mut checks = db
            .conn
            .query(
                "SELECT check_state, description FROM patchwork_outbox WHERE patch_msg_id = ?",
                libsql::params!["<v2@example.org>"],
            )
            .await?;
        let check = checks.next().await?.expect("a Patchwork check");
        assert_eq!(check.get::<String>(0)?, "success");
        assert!(check.get::<String>(1)?.contains("unchanged"));
        assert!(checks.next().await?.is_none(), "exactly one check");
        let mut mail = db
            .conn
            .query(
                "SELECT COUNT(*) FROM email_outbox WHERE patch_id = ?",
                libsql::params![v2_patch],
            )
            .await?;
        assert_eq!(mail.next().await?.unwrap().get::<i64>(0)?, 0);
        // An embargo release finds the patch through this listing.
        assert_eq!(
            db.get_inherited_clean_patches(v2_ps).await?,
            vec![("<v2@example.org>".to_string(), 1)]
        );

        let mut status_rows = db
            .conn
            .query(
                "SELECT status FROM patches WHERE id = ?",
                libsql::params![v2_patch],
            )
            .await?;
        assert_eq!(
            status_rows.next().await?.unwrap().get::<String>(0)?,
            "Skipped"
        );

        // The inherited row is not itself a candidate: a v3 lands on v1.
        let (v3_ps, v3_patch) = reuse_test_series(&db, "v3", CLEAN_DIFF, CLEAN_PATCH_ID).await?;
        let picked = Reviewer::find_inherited_clean_review(
            &ctx,
            v3_ps,
            1,
            v3_patch,
            CLEAN_DIFF,
            "base-3",
            Some("prompts-a"),
        )
        .await?
        .expect("v3 inherits");
        assert_eq!(picked.review_id, prior);

        // Someone answers v2, the copy that inherited. v3 has no lineage
        // to v2 and would land on v1's review again, so the reply to the
        // inheriting copy has to count against that review.
        let reply_thread = db
            .create_thread("<v2-reply@example.org>", "v2", 1000)
            .await?;
        db.create_message(
            "<v2-reply@example.org>",
            reply_thread,
            Some("<v2@example.org>"),
            "Reviewer <reviewer@example.org>",
            "Re: v2",
            1001,
            "this leaks",
            "",
            "",
            None,
            None,
        )
        .await?;
        let refused = Reviewer::find_inherited_clean_review(
            &ctx,
            v3_ps,
            1,
            v3_patch,
            CLEAN_DIFF,
            "base-3",
            Some("prompts-a"),
        )
        .await?;
        assert!(refused.is_none());
        Ok(())
    }

    /// Each condition on reuse refuses on its own: a differing diff, a
    /// finding on the prior review, a model or prompt change, a prior
    /// review that ran less of the pipeline, an old
    /// review, and the same-baseline rule when it is switched on.
    #[tokio::test]
    async fn test_unchanged_clean_reuse_refusals() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.skip_unchanged_clean = true;
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let model = settings.ai.model.clone();

        let (v1_ps, v1_patch) = reuse_test_series(&db, "v1", CLEAN_DIFF, CLEAN_PATCH_ID).await?;
        let prior =
            reuse_test_clean_review(&db, v1_ps, v1_patch, &model, "prompts-a", "base-1").await?;
        let (cur_ps, cur_patch) = reuse_test_series(&db, "cur", CLEAN_DIFF, CLEAN_PATCH_ID).await?;

        let ctx = reuse_test_ctx(&settings, &db);
        let pick = |ctx: &ReviewContext, diff: &str, baseline: &str, prompts: &str| {
            let ctx = ctx.clone();
            let diff = diff.to_string();
            let baseline = baseline.to_string();
            let prompts = prompts.to_string();
            async move {
                Reviewer::find_inherited_clean_review(
                    &ctx,
                    cur_ps,
                    1,
                    cur_patch,
                    &diff,
                    &baseline,
                    Some(&prompts),
                )
                .await
                .map(|c| c.map(|c| c.review_id))
            }
        };

        assert_eq!(
            pick(&ctx, CLEAN_DIFF, "base-2", "prompts-a").await?,
            Some(prior)
        );

        // git patch-id would call a reindented hunk the same patch; the
        // byte comparison does not.
        let reindented = CLEAN_DIFF.replace("+\tb", "+    b");
        assert_eq!(pick(&ctx, &reindented, "base-2", "prompts-a").await?, None);

        // Prompt or model change.
        assert_eq!(pick(&ctx, CLEAN_DIFF, "base-2", "prompts-b").await?, None);
        let mut other_model = settings.clone();
        other_model.ai.model = format!("{model}-next");
        assert_eq!(
            pick(
                &reuse_test_ctx(&other_model, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            None
        );
        let mut any_model = other_model.clone();
        any_model.review.skip_unchanged_clean_any_model = true;
        assert_eq!(
            pick(
                &reuse_test_ctx(&any_model, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-b"
            )
            .await?,
            Some(prior)
        );

        // A cheap pass or a stage subset lends its verdict only to a
        // review narrowed the same way, and any_model does not waive that.
        let mut cheap = settings.clone();
        cheap.review.cheap = true;
        let mut subset = settings.clone();
        subset.review.stages = Some(vec!["security".to_string(), "locking".to_string()]);
        let mut subset_reordered = settings.clone();
        subset_reordered.review.stages = Some(vec!["locking".to_string(), "security".to_string()]);
        let mut full_any_model = settings.clone();
        full_any_model.review.skip_unchanged_clean_any_model = true;
        for narrowed in [&cheap, &subset] {
            // The full review on record covers a narrower run.
            db.set_review_coverage(prior, &crate::db::ReviewCoverage::default())
                .await?;
            assert_eq!(
                pick(
                    &reuse_test_ctx(narrowed, &db),
                    CLEAN_DIFF,
                    "base-2",
                    "prompts-a"
                )
                .await?,
                Some(prior)
            );
            db.set_review_coverage(
                prior,
                &Reviewer::review_coverage(narrowed, CLEAN_DIFF).await,
            )
            .await?;
            for wants_more in [&settings, &full_any_model] {
                assert_eq!(
                    pick(
                        &reuse_test_ctx(wants_more, &db),
                        CLEAN_DIFF,
                        "base-2",
                        "prompts-a"
                    )
                    .await?,
                    None
                );
            }
            assert_eq!(
                pick(
                    &reuse_test_ctx(narrowed, &db),
                    CLEAN_DIFF,
                    "base-2",
                    "prompts-a"
                )
                .await?,
                Some(prior)
            );
        }
        // The prior review is still the stage subset here.
        assert_eq!(
            pick(
                &reuse_test_ctx(&subset_reordered, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );
        assert_eq!(
            pick(
                &reuse_test_ctx(&cheap, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            None
        );
        db.set_review_coverage(prior, &crate::db::ReviewCoverage::default())
            .await?;

        // A pre-TLA clean review must not cover a TLA-enabled or --stages tla run
        // on an eligible Linux patch when jar_path exists on disk.
        let tla_jar_dir = tempdir()?;
        let tla_jar = tla_jar_dir.path().join("tla2tools.jar");
        std::fs::write(&tla_jar, b"jar")?;
        let mut with_tla = settings.clone();
        with_tla.review.tla.enabled = true;
        with_tla.review.tla.jar_path = Some(tla_jar.clone());
        let mut tla_subset = with_tla.clone();
        tla_subset.review.stages = Some(vec!["tla".to_string()]);
        assert!(Reviewer::review_coverage(&with_tla, CLEAN_DIFF).await.tla);
        assert!(Reviewer::review_coverage(&tla_subset, CLEAN_DIFF).await.tla);
        assert_eq!(
            pick(
                &reuse_test_ctx(&with_tla, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            None
        );
        assert_eq!(
            pick(
                &reuse_test_ctx(&tla_subset, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            None
        );

        // Missing jar, non-Linux project, non-TLA stage subset, oversized diff,
        // cheap mode, and combined analysis stage must not record tla = true
        // and must continue reusing pre-TLA clean reviews.
        let mut missing_jar = with_tla.clone();
        missing_jar.review.tla.jar_path = Some(tla_jar_dir.path().join("missing.jar"));
        assert!(
            !Reviewer::review_coverage(&missing_jar, CLEAN_DIFF)
                .await
                .tla
        );
        assert_eq!(
            pick(
                &reuse_test_ctx(&missing_jar, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );

        let mut non_linux = with_tla.clone();
        non_linux.project.kind = Some(crate::project::ProjectId::Gcc);
        assert!(!Reviewer::review_coverage(&non_linux, CLEAN_DIFF).await.tla);
        assert_eq!(
            pick(
                &reuse_test_ctx(&non_linux, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );

        let mut non_tla_subset = with_tla.clone();
        non_tla_subset.review.stages = Some(vec!["security".to_string()]);
        assert!(
            !Reviewer::review_coverage(&non_tla_subset, CLEAN_DIFF)
                .await
                .tla
        );
        assert_eq!(
            pick(
                &reuse_test_ctx(&non_tla_subset, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );

        let mut oversized = with_tla.clone();
        oversized.review.tla.max_exec_lines = 1; // CLEAN_DIFF has 2 exec lines
        assert!(!Reviewer::review_coverage(&oversized, CLEAN_DIFF).await.tla);
        assert_eq!(
            pick(
                &reuse_test_ctx(&oversized, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );
        // Explicit --stages tla overrides max_exec_lines, so it still requires tla = true.
        let mut oversized_manual = oversized.clone();
        oversized_manual.review.stages = Some(vec!["tla".to_string()]);
        assert!(
            Reviewer::review_coverage(&oversized_manual, CLEAN_DIFF)
                .await
                .tla
        );
        assert_eq!(
            pick(
                &reuse_test_ctx(&oversized_manual, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            None
        );

        let mut cheap_tla = with_tla.clone();
        cheap_tla.review.cheap = true;
        assert!(!Reviewer::review_coverage(&cheap_tla, CLEAN_DIFF).await.tla);

        let mut combined_tla = with_tla.clone();
        combined_tla.review.stages = Some(vec!["analysis".to_string()]);
        assert!(
            !Reviewer::review_coverage(&combined_tla, CLEAN_DIFF)
                .await
                .tla
        );

        db.set_review_coverage(
            prior,
            &Reviewer::review_coverage(&with_tla, CLEAN_DIFF).await,
        )
        .await?;
        assert_eq!(
            pick(
                &reuse_test_ctx(&with_tla, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );
        assert_eq!(
            pick(
                &reuse_test_ctx(&tla_subset, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            Some(prior)
        );
        db.set_review_coverage(prior, &crate::db::ReviewCoverage::default())
            .await?;

        // Same-baseline rule, when asked for.
        let mut strict = settings.clone();
        strict.review.skip_unchanged_clean_require_same_baseline = true;
        let strict_ctx = reuse_test_ctx(&strict, &db);
        assert_eq!(
            pick(&strict_ctx, CLEAN_DIFF, "base-2", "prompts-a").await?,
            None
        );
        assert_eq!(
            pick(&strict_ctx, CLEAN_DIFF, "base-1", "prompts-a").await?,
            Some(prior)
        );

        // Too old for a one-day bound, young enough for the default.
        let mut recent_only = settings.clone();
        recent_only.review.skip_unchanged_clean_max_age_days = 1;
        let two_days_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64
            - 2 * 86_400;
        db.conn
            .execute(
                "UPDATE reviews SET created_at = ? WHERE id = ?",
                libsql::params![two_days_ago, prior],
            )
            .await?;
        assert_eq!(
            pick(
                &reuse_test_ctx(&recent_only, &db),
                CLEAN_DIFF,
                "base-2",
                "prompts-a"
            )
            .await?,
            None
        );
        assert_eq!(
            pick(&ctx, CLEAN_DIFF, "base-2", "prompts-a").await?,
            Some(prior)
        );

        // Someone replied to the copy that was reviewed. The current patch
        // has no lineage to it, so only the lookup can notice.
        let reply_thread = db
            .create_thread("<v1-reply@example.org>", "v1", 1000)
            .await?;
        db.create_message(
            "<v1-reply@example.org>",
            reply_thread,
            Some("<v1@example.org>"),
            "Reviewer <reviewer@example.org>",
            "Re: v1",
            1001,
            "this leaks",
            "",
            "",
            None,
            None,
        )
        .await?;
        assert_eq!(pick(&ctx, CLEAN_DIFF, "base-2", "prompts-a").await?, None);
        db.conn
            .execute(
                "DELETE FROM messages WHERE message_id = '<v1-reply@example.org>'",
                (),
            )
            .await?;
        assert_eq!(
            pick(&ctx, CLEAN_DIFF, "base-2", "prompts-a").await?,
            Some(prior)
        );

        // A newer review of the same diff that found something overrules
        // the older clean verdict, even on another model.
        let (mid_ps, mid_patch) = reuse_test_series(&db, "mid", CLEAN_DIFF, CLEAN_PATCH_ID).await?;
        let newer =
            reuse_test_clean_review(&db, mid_ps, mid_patch, "other-model", "prompts-z", "base-9")
                .await?;
        db.create_finding(Finding {
            review_id: newer,
            severity: Severity::Low,
            severity_explanation: None,
            problem: "nit".to_string(),
            preexisting: Some(false),
            locations: None,
        })
        .await?;
        assert_eq!(pick(&ctx, CLEAN_DIFF, "base-2", "prompts-a").await?, None);
        Ok(())
    }

    /// With the same-baseline rule on, an unchanged patch inherits only
    /// when the patches ahead of it in the series are unchanged as well.
    #[tokio::test]
    async fn test_same_baseline_rule_covers_earlier_patches() -> Result<()> {
        const FIRST: &str = "diff --git a/g.c b/g.c\n--- a/g.c\n+++ b/g.c\n@@ -1 +1 @@\n-x\n+y\n";
        const FIRST_ID: &str = "1111111111111111111111111111111111111111";

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.skip_unchanged_clean = true;
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let model = settings.ai.model.clone();

        // A two-patch series: `first` as 1/2 and CLEAN_DIFF as 2/2.
        let series = |tag: &'static str, first: String| {
            let db = db.clone();
            async move {
                let (ps, _) = reuse_test_series(&db, tag, &first, FIRST_ID).await?;
                let msg_id = format!("<{tag}-2@example.org>");
                let thread_id = db.create_thread(&msg_id, tag, 1000).await?;
                db.create_message(
                    &msg_id, thread_id, None, "Author", tag, 1000, "Body", "", "", None, None,
                )
                .await?;
                let second = db
                    .create_patch_with_git_patch_id(
                        ps,
                        &msg_id,
                        2,
                        CLEAN_DIFF,
                        Some(CLEAN_PATCH_ID),
                    )
                    .await?;
                anyhow::Ok((ps, second))
            }
        };

        let (v1_ps, v1_second) = series("v1", FIRST.to_string()).await?;
        let prior =
            reuse_test_clean_review(&db, v1_ps, v1_second, &model, "prompts-a", "base-1").await?;
        let (same_ps, same_second) = series("same", FIRST.to_string()).await?;
        let (changed_ps, changed_second) = series("changed", FIRST.replace("+y", "+z")).await?;

        let mut strict = settings.clone();
        strict.review.skip_unchanged_clean_require_same_baseline = true;
        let pick = |settings: &Settings, ps: i64, patch: i64| {
            let ctx = reuse_test_ctx(settings, &db);
            async move {
                Reviewer::find_inherited_clean_review(
                    &ctx,
                    ps,
                    2,
                    patch,
                    CLEAN_DIFF,
                    "base-1",
                    Some("prompts-a"),
                )
                .await
                .map(|c| c.map(|c| c.review_id))
            }
        };

        assert_eq!(pick(&strict, same_ps, same_second).await?, Some(prior));
        assert_eq!(pick(&strict, changed_ps, changed_second).await?, None);
        // The default accepts the drift, as it accepts a moved baseline.
        assert_eq!(
            pick(&settings, changed_ps, changed_second).await?,
            Some(prior)
        );
        Ok(())
    }

    /// The gate in front of the lookup: the setting, a rerun's raised
    /// review count, and prior-version context that needs the audit.
    #[tokio::test]
    async fn test_may_inherit_clean_verdict_gate() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let off = reuse_test_ctx(&settings, &db);
        assert!(!Reviewer::may_inherit_clean_verdict(&off, &json!({}), 1));

        settings.review.skip_unchanged_clean = true;
        let on = reuse_test_ctx(&settings, &db);
        assert!(Reviewer::may_inherit_clean_verdict(&on, &json!({}), 1));

        let mut rerun = reuse_test_ctx(&settings, &db);
        rerun.target_review_count = 2;
        assert!(!Reviewer::may_inherit_clean_verdict(&rerun, &json!({}), 1));

        let payload = |pvc: Value| {
            json!({ "patches": [
                { "index": 1, "prior_version_context": pvc },
                { "index": 2, "prior_version_context": { "prior_findings": [{}], "discussion_threads": [] } },
            ] })
        };
        assert!(Reviewer::may_inherit_clean_verdict(
            &on,
            &payload(Value::Null),
            1
        ));
        assert!(Reviewer::may_inherit_clean_verdict(
            &on,
            &payload(json!({ "prior_findings": [], "discussion_threads": [] })),
            1
        ));
        assert!(!Reviewer::may_inherit_clean_verdict(
            &on,
            &payload(json!({ "prior_findings": [{}], "discussion_threads": [] })),
            1
        ));
        assert!(!Reviewer::may_inherit_clean_verdict(
            &on,
            &payload(json!({ "prior_findings": [], "discussion_threads": [{}] })),
            1
        ));
        // Patch 2 carries findings; patch 1 is judged on its own context.
        assert!(!Reviewer::may_inherit_clean_verdict(
            &on,
            &payload(Value::Null),
            2
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_known_related_disclosures_skip_own_unmailed_reservations() -> Result<()> {
        use crate::db::{DisclosureRelation, NewPreexistingDisclosure};
        use crate::related_preexisting::{BugKey, RelatedPreexistingMode};

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let mut ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None).unwrap()),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        let candidate = |problem: &str| {
            let key = BugKey::new(
                problem,
                Some(&json!([{"file": "mm/foo.c", "function_or_symbol": problem}])),
            );
            NewPreexistingDisclosure {
                fingerprint: key.fingerprint.clone(),
                problem: problem.to_string(),
                severity: Severity::High,
                relation: DisclosureRelation::SameCode,
                locations_json: "[]".to_string(),
                bug_key_json: serde_json::to_string(&key).unwrap(),
                report_text: "note".to_string(),
                files: key.files,
                bug_id: None,
                bugid: None,
            }
        };
        let any = |_: &NewPreexistingDisclosure, _: &crate::db::PreexistingDisclosure| false;
        // Mailed by another series, reserved by another series, mailed by
        // this patch, and reserved (unmailed) by this patch.
        db.reserve_preexisting_disclosures("other-mailed", &[candidate("a")], any)
            .await?;
        db.mark_preexisting_disclosed("other-mailed").await?;
        db.reserve_preexisting_disclosures("other-reserved", &[candidate("b")], any)
            .await?;
        db.reserve_preexisting_disclosures("own", &[candidate("c")], any)
            .await?;
        db.mark_preexisting_disclosed("own").await?;
        db.reserve_preexisting_disclosures("own", &[candidate("d")], any)
            .await?;

        let diffs = vec![(
            1,
            1,
            "diff --git a/mm/foo.c b/mm/foo.c\n--- a/mm/foo.c\n+++ b/mm/foo.c\n".to_string(),
            "subject".to_string(),
            "author".to_string(),
            0,
            "own".to_string(),
        )];

        assert!(
            Reviewer::known_related_disclosures(&ctx, &diffs)
                .await
                .is_empty()
        );

        ctx.worker_overrides.related_preexisting = RelatedPreexistingMode::Enabled {
            min_severity: crate::db::SeverityFloor::High,
        };
        let mut symbols: Vec<String> = Reviewer::known_related_disclosures(&ctx, &diffs)
            .await
            .into_iter()
            .flat_map(|k| k.symbols)
            .collect();
        symbols.sort();
        assert_eq!(symbols, vec!["a", "b", "c"]);

        db.execute(
            "INSERT INTO bugs (id, bugid, title, lifecycle_status, pipeline_state, reporter,
                               reported_at, created_at, updated_at)
             VALUES (101, 'linux-bug-101', 'open bug', 'open', 'succeeded', 'r', 0, 0, 0),
                    (102, 'linux-bug-102', 'already disclosed', 'open', 'succeeded', 'r', 0, 0, 0)",
            (),
        )
        .await?;
        db.execute(
            r#"INSERT INTO bug_enrichments (bug_id, kind, tool, created_at, data_json)
               VALUES (101, 'verification', 'verify', 0, '{"description":"open bug","severity":"High","locations":[{"file":"mm/foo.c","function":"foo"}]}'),
                      (102, 'verification', 'verify', 0, '{"description":"already disclosed","severity":"High","locations":[{"file":"mm/foo.c","function":"bar"}]}')"#,
            (),
        )
        .await?;
        let mut disclosed = candidate("e");
        disclosed.bug_id = Some(102);
        disclosed.bugid = Some("linux-bug-102".to_string());
        db.reserve_preexisting_disclosures("other-reserved-bug", &[disclosed], any)
            .await?;

        let candidates = Reviewer::candidate_related_bugs(&ctx, &diffs).await;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["bug_id"], json!(101));
        assert!(candidates[0].get("bugid").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_skip_ignored_files() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.ignore_files = vec!["ignored.txt".to_string(), "ignore_dir/".to_string()];

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let quota_manager = Arc::new(QuotaManager::new());
        let provider = Arc::new(MockProvider);

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(56)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None).unwrap()),
            quota_manager,
            target_review_count: 1,
            provider,
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        // Create dummy patchset and patch in DB
        let thread_id = db.create_thread("msg_id_1", "Subject", 1000).await?;

        // Create messages for patches
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        db.create_message(
            "msg_id_p2",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        db.create_message(
            "msg_id_p3",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;

        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id_1", "Subject", "Author", 1000, 1, 1, "", "", None, 1,
                None, false, None, None,
            )
            .await?
            .expect("Failed to create patchset");

        // Case 1: Ignored file
        let diff_ignored = "diff --git a/ignored.txt b/ignored.txt\nindex ...";
        let p_id = db.create_patch(ps_id, "msg_id_p1", 1, diff_ignored).await?;

        let result = Reviewer::process_patch_review(
            &ctx,
            ps_id,
            p_id,
            1,
            "HEAD",
            None,
            &json!({}),
            None,
            None,
            None,
            diff_ignored,
            None,
        )
        .await?;

        // Should return Success (because it's skipped gracefully)
        match result {
            PatchResult::Success => {}
            _ => panic!("Expected Success for skipped review"),
        }

        // Verify DB status
        let mut rows = db
            .conn
            .query(
                "SELECT status, result_description FROM reviews WHERE patch_id = ?",
                libsql::params![p_id],
            )
            .await?;
        let row = rows.next().await?.expect("No review found");
        let status: String = row.get(0)?;
        let description: String = row.get(1).unwrap_or_default();

        assert_eq!(status, "Skipped");
        assert!(description.contains("touches only ignored files"));

        // Case 2: Ignored directory prefix
        let diff_dir = "diff --git a/ignore_dir/subfile.c b/ignore_dir/subfile.c\n...";
        let p_id_2 = db.create_patch(ps_id, "msg_id_p2", 2, diff_dir).await?;

        let result = Reviewer::process_patch_review(
            &ctx,
            ps_id,
            p_id_2,
            2,
            "HEAD",
            None,
            &json!({}),
            None,
            None,
            None,
            diff_dir,
            None,
        )
        .await?;

        match result {
            PatchResult::Success => {}
            _ => panic!("Expected Success for skipped review"),
        }

        let mut rows = db
            .conn
            .query(
                "SELECT status FROM reviews WHERE patch_id = ?",
                libsql::params![p_id_2],
            )
            .await?;
        let row = rows.next().await?.expect("No review found");
        let status: String = row.get(0)?;
        assert_eq!(status, "Skipped");

        // Case 3: Mixed (Ignored + Not Ignored) -> Should NOT skip
        let diff_mixed = "diff --git a/ignored.txt b/ignored.txt\n...\ndiff --git a/src/main.rs b/src/main.rs\n...";
        let p_id_3 = db.create_patch(ps_id, "msg_id_p3", 3, diff_mixed).await?;

        let _result = Reviewer::process_patch_review(
            &ctx,
            ps_id,
            p_id_3,
            3,
            "HEAD",
            None,
            &json!({}),
            None,
            None,
            None,
            diff_mixed,
            None,
        )
        .await;

        // Even if it fails to run tool across retries, it must reuse the single
        // review row rather than stranding extra Failed rows per retry, and
        // must not mark the review "Skipped".
        let mut rows = db
            .conn
            .query(
                "SELECT status FROM reviews WHERE patch_id = ?",
                libsql::params![p_id_3],
            )
            .await?;
        let row = rows
            .next()
            .await?
            .expect("Expected a single review row for p_id_3");
        let status: String = row.get(0)?;
        assert_eq!(status, "Failed");
        assert!(
            rows.next().await?.is_none(),
            "Retries must reuse the same review row instead of stranding extra Failed rows"
        );

        Ok(())
    }

    struct MockProviderWithUsage {
        prompt_tokens: usize,
        completion_tokens: usize,
        cached_tokens: usize,
    }

    #[async_trait]
    impl AiProvider for MockProviderWithUsage {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            Ok(AiResponse {
                content: Some("Mocked AI response".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: Some(crate::ai::AiUsage {
                    prompt_tokens: self.prompt_tokens,
                    completion_tokens: self.completion_tokens,
                    total_tokens: self.prompt_tokens + self.completion_tokens,
                    reasoning_tokens: None,
                    cached_tokens: Some(self.cached_tokens),
                }),
                truncated: false,
            })
        }
        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 1000,
            }
        }
    }

    async fn run_two_request_mock(settings: Settings, provider: Arc<dyn AiProvider>) -> Result<()> {
        // Mock binary: sends two consecutive AI requests then a final result.
        let mock_script = r#"#!/bin/bash
read -r input || exit 1
echo '{"type": "ai_request", "payload": {"messages": [{"role": "user", "content": "first"}], "temperature": 0.5}}'
read -r ai_response || exit 1
case "$ai_response" in *'"type":"error"'*) while read -r _; do :; done; exit 1 ;; esac
echo '{"type": "ai_request", "payload": {"messages": [{"role": "user", "content": "second"}], "temperature": 0.5}}'
read -r ai_response || exit 1
case "$ai_response" in *'"type":"error"'*) while read -r _; do :; done; exit 1 ;; esac
echo '{"patchset_id": 1, "patches": [{"index": 1, "status": "applied"}]}'
"#;
        run_mock_child(settings, provider, mock_script)
            .await
            .map(|_| ())
    }

    /// Runs the parent side of a review against a scripted child.
    async fn run_mock_child(
        settings: Settings,
        provider: Arc<dyn AiProvider>,
        mock_script: &str,
    ) -> Result<(Value, Arc<Database>)> {
        let temp_dir = tempdir()?;
        let bin_path = temp_dir.path().join("mock_review");
        crate::test_support::write_executable_script(&bin_path, mock_script);

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let quota_manager = Arc::new(QuotaManager::new());

        let thread_id = db.create_thread("msg_id_1", "Subject", 1000).await?;
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id_1", "Subject", "Author", 1000, 1, 1, "", "", None, 1,
                None, false, None, None,
            )
            .await?
            .unwrap();
        let p_id = db
            .create_patch(ps_id, "msg_id_p1", 1, "diff --git a/foo.c b/foo.c\n+int x;")
            .await?;
        let review_id = db
            .create_review(ps_id, Some(p_id), "mock", "mock", None, None)
            .await?;

        let output = run_review_tool_with_cmd(
            Command::new(&bin_path),
            ps_id,
            &json!({}),
            &settings,
            db.clone(),
            "HEAD",
            Some(1),
            None,
            quota_manager,
            review_id,
            None,
            provider,
            Arc::new(Semaphore::new(56)),
        )
        .await?;
        Ok((output, db))
    }

    struct MockAgentProvider;

    #[async_trait]
    impl AiProvider for MockAgentProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            assert!(
                crate::ai::agent_tools::ENDPOINT
                    .try_with(|endpoint| endpoint.is_valid())
                    .unwrap_or(false)
            );
            Ok(AiResponse {
                content: Some("ok".into()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn uses_agent_tools(&self) -> bool {
            true
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock-agent".into(),
                context_window_size: 1000,
            }
        }
    }

    #[tokio::test]
    async fn parent_selects_and_scopes_agent_bridge() -> Result<()> {
        let provider = MockAgentProvider;
        assert_eq!(
            worker_ai_provider("AGY-ACP", provider.uses_agent_tools()),
            "stdio-agy-acp"
        );
        let request = AiRequest {
            tools: Some(vec![crate::ai::AiTool {
                name: "lookup".into(),
                description: "Read".into(),
                parameters: json!({"type":"object"}),
            }]),
            ..Default::default()
        };
        let endpoint = json!({
            "port": 1234,
            "secret": "60cfa6ac-2ae8-4fc0-b463-81e150968243"
        });
        let reply =
            generate_for_worker(&provider, &request, Some(endpoint.clone()), String::new()).await?;
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert!(crate::ai::agent_tools::ENDPOINT.try_with(|_| ()).is_err());
        assert!(
            generate_for_worker(&provider, &request, None, String::new())
                .await
                .unwrap_err()
                .to_string()
                .contains("missing session tool bridge")
        );
        let bad = json!({"port": 0, "secret": endpoint["secret"]});
        assert!(
            generate_for_worker(&provider, &request, Some(bad), String::new())
                .await
                .unwrap_err()
                .to_string()
                .contains("invalid session tool bridge")
        );
        Ok(())
    }

    #[tokio::test]
    async fn parent_ignores_agent_bridge_for_other_providers() -> Result<()> {
        struct PlainProvider;
        #[async_trait]
        impl AiProvider for PlainProvider {
            async fn generate_content(&self, _: AiRequest) -> Result<AiResponse> {
                assert!(crate::ai::agent_tools::ENDPOINT.try_with(|_| ()).is_err());
                Ok(AiResponse {
                    content: None,
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    usage: None,
                    truncated: false,
                })
            }
            fn get_capabilities(&self) -> ProviderCapabilities {
                ProviderCapabilities {
                    model_name: "plain".into(),
                    context_window_size: 1000,
                }
            }
        }
        let provider = PlainProvider;
        assert_eq!(
            worker_ai_provider("gemini", provider.uses_agent_tools()),
            "stdio-gemini"
        );
        generate_for_worker(
            &provider,
            &AiRequest::default(),
            Some(json!({"invalid":true})),
            String::new(),
        )
        .await?;
        Ok(())
    }

    #[test]
    fn parent_decodes_agent_tool_usage_without_a_child_process() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.ai.provider = "AGY-ACP".into();
        settings.ai.model = "gemini-4-hydrogen".into();
        let rows = agent_tool_usages(
            &json!([{"name":"lookup","arguments":{"id":1},"output_length":12}]),
            7,
            &settings,
        )?;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.review_id, 7);
        assert_eq!(row.provider, "AGY-ACP");
        assert_eq!(row.model, "gemini-4-hydrogen");
        assert_eq!(row.tool_name, "lookup");
        assert_eq!(row.arguments.as_deref(), Some(r#"{"id":1}"#));
        assert_eq!(row.output_length, 12);
        assert!(agent_tool_usages(&json!({"name":"lookup"}), 7, &settings).is_err());
        assert!(agent_tool_usages(&json!([{"name":"lookup"}]), 7, &settings).is_err());
        let invalid = json!([
            {"name":"lookup","arguments":{"id":1},"output_length":12},
            {"name":"other","arguments":{},"output_length":u64::MAX}
        ]);
        assert!(agent_tool_usages(&invalid, 7, &settings).is_err());
        assert!(agent_tool_usages(&json!([]), 7, &settings)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn parent_records_agent_usage_before_worker_completion() -> Result<()> {
        let script = r#"#!/bin/sh
read -r input || exit 1
echo '{"type":"ai_request","tx_id":1,"agent_tools":{"port":1234,"secret":"60cfa6ac-2ae8-4fc0-b463-81e150968243"},"payload":{"messages":[],"tools":[{"name":"lookup","description":"Read","parameters":{}}]}}'
read -r reply || exit 1
echo '{"type":"agent_tool_usages","payload":[{"name":"lookup","arguments":{"id":1},"output_length":13},{"name":"other","arguments":{},"output_length":7}]}'
printf '{"patchset_id":1,"reply":%s}\n' "$reply"
"#;
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".into();
        settings.ai.provider = "agy-acp".into();
        let (output, db) = run_mock_child(settings, Arc::new(MockAgentProvider), script).await?;
        assert_eq!(output["reply"]["payload"]["content"], "ok", "{output}");
        let mut rows = db
            .conn
            .query(
                "SELECT tool_name, output_length FROM tool_usages ORDER BY id",
                (),
            )
            .await?;
        let row = rows.next().await?.unwrap();
        assert_eq!(row.get::<String>(0)?, "lookup");
        assert_eq!(row.get::<i64>(1)?, 13);
        let row = rows.next().await?.unwrap();
        assert_eq!(row.get::<String>(0)?, "other");
        assert_eq!(row.get::<i64>(1)?, 7);
        assert!(rows.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn parent_forwards_lifecycle_cancels_inflight_and_closes_idle_on_eof() -> Result<()> {
        use crate::ai::conversation::{Checkpoint, Event};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Cancelled(Arc<AtomicBool>);
        impl Drop for Cancelled {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        struct Lifecycle {
            closed: std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>,
            checkpoints: std::sync::Mutex<Vec<uuid::Uuid>>,
            marker: std::path::PathBuf,
            aborted: Arc<AtomicBool>,
        }
        #[async_trait]
        impl AiProvider for Lifecycle {
            async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
                let wait =
                    request.messages.first().and_then(|m| m.content.as_deref()) == Some("wait");
                if wait {
                    let _cancelled = Cancelled(self.aborted.clone());
                    tokio::fs::write(&self.marker, b"started").await?;
                    return std::future::pending().await;
                }
                Ok(AiResponse {
                    content: Some("ok".into()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    usage: None,
                    truncated: false,
                })
            }
            fn uses_agent_tools(&self) -> bool {
                true
            }
            fn get_capabilities(&self) -> ProviderCapabilities {
                ProviderCapabilities {
                    model_name: "fixture".into(),
                    context_window_size: 1000,
                }
            }
            async fn checkpoint_conversation(&self, checkpoint: Checkpoint) -> Result<()> {
                self.checkpoints.lock().unwrap().push(checkpoint.id);
                Ok(())
            }
            fn close_conversation(&self, id: uuid::Uuid) {
                self.closed.lock().unwrap().insert(id);
            }
        }
        let temp = tempdir()?;
        let provider = Arc::new(Lifecycle {
            closed: Default::default(),
            checkpoints: Default::default(),
            marker: temp.path().join("inflight"),
            aborted: Arc::new(AtomicBool::new(false)),
        });
        let ready = temp.path().join("waiting-for-assertions");
        let release = temp.path().join("asserted-before-exit");
        let ids = [
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        ];
        let request = |id, wait| AiRequest {
            conversation_id: Some(id),
            messages: vec![crate::ai::AiMessage {
                role: crate::ai::AiRole::User,
                content: Some(if wait { "wait" } else { "start" }.into()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            ..Default::default()
        };
        let envelope =
            |id, tx, wait| json!({"type":"ai_request","tx_id":tx,"payload":request(id,wait)});
        let checkpoint = json!({"type":"ai_conversation","payload":Event::Checkpoint(
            Checkpoint::new(&request(ids[0],false),&[])?) });
        let close = |id| json!({"type":"ai_conversation","payload":Event::Close {id}});
        let script = format!(
            r#"#!/bin/sh
read -r input || exit 1
echo '{}'
read -r reply || exit 1
echo '{}'
echo '{}'
echo '{}'
read -r reply || exit 1
echo '{}'
while ! test -e '{}'; do sleep 0.01; done
echo '{}'
echo '{}'
read -r reply || exit 1
touch '{}'
while ! test -e '{}'; do sleep 0.01; done
printf '{{"patchset_id":1,"reply":%s}}\n' "$reply"
"#,
            envelope(ids[0], 1, false),
            checkpoint,
            close(ids[0]),
            envelope(ids[1], 2, false),
            envelope(ids[1], 3, true),
            provider.marker.display(),
            close(ids[1]),
            envelope(ids[2], 4, false),
            ready.display(),
            release.display(),
        );
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".into();
        settings.ai.provider = "agy-acp".into();
        let assert_before_exit = async {
            while !tokio::fs::try_exists(&ready).await? {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            loop {
                let handled = {
                    let closed = provider.closed.lock().unwrap();
                    let handled = closed.contains(&ids[0])
                        && closed.contains(&ids[1])
                        && provider.aborted.load(Ordering::Acquire);
                    if handled {
                        assert!(
                            !closed.contains(&ids[2]),
                            "idle conversation closed before EOF"
                        );
                    }
                    handled
                };
                if handled {
                    break;
                }
                tokio::task::yield_now().await;
            }
            tokio::fs::write(&release, b"checked").await?;
            Ok::<_, anyhow::Error>(())
        };
        let ((output, _), ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::try_join!(
                run_mock_child(settings.clone(), provider.clone(), &script),
                assert_before_exit,
            )
        })
        .await??;
        assert_eq!(output["reply"]["tx_id"], 4);
        assert_eq!(*provider.checkpoints.lock().unwrap(), vec![ids[0]]);
        let closed = provider.closed.lock().unwrap().clone();
        assert!(ids.iter().all(|id| closed.contains(id)), "{closed:?}");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !provider.aborted.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let eof_id = uuid::Uuid::new_v4();
        let eof_script = format!(
            r#"#!/bin/sh
read -r input || exit 1
echo '{}'
read -r reply || exit 1
exit 0
"#,
            envelope(eof_id, 1, false)
        );
        let eof = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_mock_child(settings, provider.clone(), &eof_script),
        )
        .await?;
        assert!(eof.is_err(), "missing final worker JSON was accepted");
        assert!(provider.closed.lock().unwrap().contains(&eof_id));
        Ok(())
    }

    #[tokio::test]
    async fn parent_preserves_per_model_usage_tool_attribution_and_error_chains() -> Result<()> {
        use crate::ai::{AiResponseProvenance, ToolCall};

        fn usage(prompt: usize, completion: usize, cached: usize) -> AiUsage {
            AiUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
                cached_tokens: Some(cached),
                reasoning_tokens: None,
            }
        }

        struct RoutedProvider;
        #[async_trait]
        impl AiProvider for RoutedProvider {
            async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
                if request.context_tag.as_deref() == Some("error") {
                    crate::ai::report_failed_usage("primary".into(), usage(4, 1, 2));
                    crate::ai::report_failed_usage("fallback".into(), usage(2, 1, 1));
                    return Err(anyhow::anyhow!("inner").context("middle").context("outer"));
                }
                Ok(AiResponse {
                    content: None,
                    thought: None,
                    thought_signature: None,
                    truncated: false,
                    usage: Some(usage(8, 2, 3)),
                    tool_calls: Some(vec![ToolCall {
                        id: "call".into(),
                        function_name: "read".into(),
                        arguments: json!({}),
                        thought_signature: None,
                    }]),
                })
            }

            fn get_capabilities(&self) -> ProviderCapabilities {
                ProviderCapabilities {
                    model_name: "configured".into(),
                    context_window_size: 1000,
                }
            }

            fn response_model(&self, _: &AiRequest) -> String {
                "primary".into()
            }

            fn response_provenance(&self, request: &AiRequest) -> Option<AiResponseProvenance> {
                (request.context_tag.as_deref() == Some("routed")).then(|| AiResponseProvenance {
                    answer_model: "fallback".into(),
                    usage_by_model: vec![
                        ("primary".into(), usage(3, 1, 1)),
                        ("fallback".into(), usage(5, 1, 2)),
                    ],
                })
            }
        }

        let script = r#"#!/bin/bash
read -r input || exit 1
echo '{"type":"ai_request","tx_id":1,"payload":{"messages":[],"context_tag":"routed"}}'
read -r first || exit 1
echo '{"type":"ai_request","tx_id":2,"payload":{"messages":[],"context_tag":"direct"}}'
read -r second || exit 1
echo '{"type":"ai_request","tx_id":3,"payload":{"messages":[],"context_tag":"error"}}'
read -r last || exit 1
printf '{"patchset_id":1,"tokens_in":16,"tokens_out":4,"tokens_cached":6,"last_reply":%s}\n' "$last"
"#;
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".into();
        let (output, db) = run_mock_child(settings, Arc::new(RoutedProvider), script).await?;
        assert_eq!(output["last_reply"]["type"], "error");
        assert_eq!(output["last_reply"]["tx_id"], 3);
        assert_eq!(
            output["last_reply"]["payload"]["message"],
            "outer: middle: inner"
        );
        assert_eq!(
            output["model_usage"],
            json!({"primary": usage(15, 4, 6), "fallback": usage(7, 2, 3)})
        );
        assert_eq!(output["tokens_in"], 22);
        assert_eq!(output["tokens_out"], 6);
        assert_eq!(output["tokens_cached"], 9);

        // A worker that fails after parent-side failed attempts still reports
        // the charged totals rather than the worker's zero success-only sums.
        let failed_only_script = r#"#!/bin/bash
read -r input || exit 1
echo '{"type":"ai_request","tx_id":1,"payload":{"messages":[],"context_tag":"error"}}'
read -r last || exit 1
printf '{"patchset_id":1,"error":"failed","tokens_in":0,"tokens_out":0,"tokens_cached":0}\n'
"#;
        let mut failed_settings = Settings::new()?;
        failed_settings.database.url = ":memory:".into();
        let (failed_output, _) = run_mock_child(
            failed_settings,
            Arc::new(RoutedProvider),
            failed_only_script,
        )
        .await?;
        assert_eq!(
            failed_output["model_usage"],
            json!({"primary": usage(4, 1, 2), "fallback": usage(2, 1, 1)})
        );
        assert_eq!(failed_output["tokens_in"], 6);
        assert_eq!(failed_output["tokens_out"], 2);
        assert_eq!(failed_output["tokens_cached"], 3);
        let mut rows = db
            .conn
            .query("SELECT model FROM tool_usages ORDER BY id", ())
            .await?;
        for expected in ["fallback", "primary"] {
            assert_eq!(rows.next().await?.unwrap().get::<String>(0)?, expected);
        }
        assert!(rows.next().await?.is_none());
        Ok(())
    }

    /// Records the conversation ID of every request the parent forwards.
    #[derive(Default)]
    struct ConversationIdRecorder {
        ids: std::sync::Mutex<Vec<Option<uuid::Uuid>>>,
    }

    #[async_trait]
    impl AiProvider for ConversationIdRecorder {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.ids.lock().unwrap().push(request.conversation_id);
            Ok(AiResponse {
                content: Some("ok".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 1000,
            }
        }
    }

    #[tokio::test]
    async fn test_parent_forwards_the_child_conversation_id() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        let id = uuid::Uuid::new_v4();
        let script = format!(
            r#"#!/bin/bash
read -r input || exit 1
echo '{{"type": "ai_request", "tx_id": 1, "payload": {{"messages": [{{"role": "user", "content": "first"}}], "conversation_id": "{id}"}}}}'
read -r ai_response || exit 1
echo '{{"type": "ai_request", "tx_id": 2, "payload": {{"messages": [{{"role": "user", "content": "second"}}]}}}}'
read -r ai_response || exit 1
echo '{{"patchset_id": 1, "patches": [{{"index": 1, "status": "applied"}}]}}'
"#
        );
        let provider = Arc::new(ConversationIdRecorder::default());

        run_mock_child(settings, provider.clone(), &script).await?;

        let ids = provider.ids.lock().unwrap().clone();
        assert_eq!(ids, vec![Some(id), None]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_calls_can_exhaust_either_budget_before_backoff() -> Result<()> {
        struct FailedProvider;
        #[async_trait]
        impl AiProvider for FailedProvider {
            async fn generate_content(&self, _: AiRequest) -> Result<AiResponse> {
                crate::ai::report_failed_usage(
                    "primary".into(),
                    AiUsage {
                        prompt_tokens: 20,
                        cached_tokens: Some(15),
                        completion_tokens: 4,
                        total_tokens: 24,
                        reasoning_tokens: None,
                    },
                );
                // The parent must not wait for another response to enforce the limit.
                std::future::pending().await
            }

            fn get_capabilities(&self) -> ProviderCapabilities {
                ProviderCapabilities {
                    model_name: "primary".into(),
                    context_window_size: 1000,
                }
            }
        }

        for (total, output, expected) in [
            (8, 0, "9 uncached input + output tokens used"),
            (9, 3, "4 output tokens used"),
        ] {
            let mut settings = Settings::new()?;
            settings.database.url = ":memory:".into();
            settings.review.max_total_tokens = total;
            settings.review.max_total_output_tokens = output;
            let err = tokio::time::timeout(
                Duration::from_secs(10),
                run_two_request_mock(settings, Arc::new(FailedProvider)),
            )
            .await?
            .unwrap_err();
            assert!(
                matches!(err.downcast_ref::<ReviewError>(),
                    Some(ReviewError::BudgetExceeded(message)) if message.contains(expected)
                ),
                "{err:#}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_token_budget_aborts_review() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        // Each turn: 800 uncached input + 100 output = 900 uncached total.
        // Budget of 1000 allows turn 1 (cumulative 900) but aborts on turn 2 (cumulative 1800).
        settings.review.max_total_tokens = 1000;
        settings.review.max_total_output_tokens = 0; // disabled

        let provider = Arc::new(MockProviderWithUsage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            cached_tokens: 200, // uncached input = 800
        });

        let err = run_two_request_mock(settings, provider)
            .await
            .expect_err("Expected token budget error");
        assert!(
            err.downcast_ref::<ReviewError>()
                .is_some_and(|re| matches!(re, ReviewError::BudgetExceeded(_))),
            "expected ReviewError::BudgetExceeded, got: {err}"
        );
        assert!(
            err.to_string().contains("Token budget exceeded"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_output_token_budget_aborts_review() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.max_total_tokens = 0; // disabled
        // Each turn produces 300 output tokens. Budget of 500 allows turn 1 but aborts on turn 2.
        settings.review.max_total_output_tokens = 500;

        let provider = Arc::new(MockProviderWithUsage {
            prompt_tokens: 100,
            completion_tokens: 300,
            cached_tokens: 0,
        });

        let err = run_two_request_mock(settings, provider)
            .await
            .expect_err("Expected output token budget error");
        assert!(
            err.downcast_ref::<ReviewError>()
                .is_some_and(|re| matches!(re, ReviewError::BudgetExceeded(_))),
            "expected ReviewError::BudgetExceeded, got: {err}"
        );
        assert!(
            err.to_string().contains("Output token budget exceeded"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_queue_notifications_mails_related_bugs_once() -> Result<()> {
        use crate::db::{DisclosureRelation, NewPreexistingDisclosure};

        let temp_dir = tempdir()?;
        let policy_path = temp_dir.path().join("email_policy.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            reply_to = ["author"]
            "#,
        )?;
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("localhost".to_string()),
            port: Some(25),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "bot@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db.create_thread("msg_id_1", "Subject", 1000).await?;
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject",
            1000,
            "Body\nSigned-off-by: Author <author@example.com>",
            "to@example.com",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id_1", "Subject", "Author", 1000, 1, 1, "", "", None, 1,
                None, false, None, None,
            )
            .await?
            .unwrap();
        let p_id = db.create_patch(ps_id, "msg_id_p1", 1, "diff").await?;
        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(
                crate::baseline::BaselineRegistry::new(Path::new("."), None, None).unwrap(),
            ),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        db.reserve_preexisting_disclosures(
            "msg_id_p1",
            &[NewPreexistingDisclosure {
                fingerprint: "fp".to_string(),
                problem: "mm: lock held on the -EINVAL return".to_string(),
                severity: Severity::High,
                relation: DisclosureRelation::SamePattern,
                locations_json: "[]".to_string(),
                bug_key_json: "{}".to_string(),
                report_text: "> return -EINVAL;\n\nThis isn't introduced by this patch, but ..."
                    .to_string(),
                files: vec!["mm/foo.c".to_string()],
                bug_id: None,
                bugid: None,
            }],
            |_, _| false,
        )
        .await?;

        // No new findings: the related bug alone gets a normal review email.
        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id,
            "msg_id_p1",
            "msg_id_1",
            1,
            "No issues found.",
            Some(&Vec::new()),
            "summary",
        )
        .await?;
        let mut rows = db
            .conn
            .query(
                "SELECT status, body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id],
            )
            .await?;
        let row = rows.next().await?.expect("expected an email");
        let status: String = row.get(0)?;
        let body: String = row.get(1)?;
        assert_eq!(status, "Pending");
        assert!(
            body.starts_with(
                "Thank you for your contribution! Sashiko AI review found no new issues\n\
                 in this patch, but noticed 1 related pre-existing issue it does not\n"
            ),
            "{body}"
        );
        assert!(
            body.contains("- [High] mm: lock held on the -EINVAL return"),
            "{body}"
        );
        assert!(body.contains("> return -EINVAL;"), "{body}");
        assert!(!body.contains("No issues found."), "{body}");
        let recorded = db.preexisting_disclosures_for_patch("msg_id_p1").await?;
        assert!(recorded[0].disclosed_at.is_some());

        // Once that email is sent, a rerun cannot queue another one; its new
        // reservations are released, while the mailed bug stays recorded.
        db.execute(
            "UPDATE email_outbox SET status = 'Sent' WHERE patch_id = ?",
            libsql::params![p_id],
        )
        .await?;
        db.reserve_preexisting_disclosures(
            "msg_id_p1",
            &[NewPreexistingDisclosure {
                fingerprint: "fp-rerun".to_string(),
                problem: "mm: another related bug".to_string(),
                severity: Severity::High,
                relation: DisclosureRelation::SameCode,
                locations_json: "[]".to_string(),
                bug_key_json: "{}".to_string(),
                report_text: "note".to_string(),
                files: vec!["mm/other.c".to_string()],
                bug_id: None,
                bugid: None,
            }],
            |_, _| false,
        )
        .await?;
        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id,
            "msg_id_p1",
            "msg_id_1",
            1,
            "No issues found.",
            Some(&Vec::new()),
            "summary",
        )
        .await?;
        let recorded = db.preexisting_disclosures_for_patch("msg_id_p1").await?;
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].fingerprint, "fp");

        // Once mailed, the bug is never reserved again, not even by this patch.
        let won = db
            .reserve_preexisting_disclosures(
                "msg_id_p2",
                &[NewPreexistingDisclosure {
                    fingerprint: "fp".to_string(),
                    problem: "same".to_string(),
                    severity: Severity::High,
                    relation: DisclosureRelation::SameCode,
                    locations_json: "[]".to_string(),
                    bug_key_json: "{}".to_string(),
                    report_text: "again".to_string(),
                    files: vec!["mm/foo.c".to_string()],
                    bug_id: None,
                    bugid: None,
                }],
                crate::related_preexisting::same_disclosed_bug,
            )
            .await?;
        assert!(won.is_empty());

        // With new findings, the related note follows the inline review
        // behind a divider, and every line we write fits in 72 columns.
        db.create_message(
            "msg_id_p3",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject 3",
            1000,
            "Body",
            "to@example.com",
            "",
            None,
            None,
        )
        .await?;
        let p3_id = db.create_patch(ps_id, "msg_id_p3", 2, "diff").await?;
        db.reserve_preexisting_disclosures(
            "msg_id_p3",
            &[NewPreexistingDisclosure {
                fingerprint: "fp3".to_string(),
                problem: "mm: refcount leak on the retry path of foo_alloc()".to_string(),
                severity: Severity::High,
                relation: DisclosureRelation::SameCode,
                locations_json: "[]".to_string(),
                bug_key_json: "{}".to_string(),
                report_text: "The retry path also leaks the reference.".to_string(),
                files: vec!["mm/bar.c".to_string()],
                bug_id: None,
                bugid: None,
            }],
            |_, _| false,
        )
        .await?;
        let findings = vec![json!({
            "problem": "mm: out_unlock frees priv->buf twice on the foo_hw_init() error path",
            "severity": "High",
            "preexisting": false
        })];
        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p3_id,
            "msg_id_p3",
            "msg_id_1",
            2,
            "> +ret = foo_hw_init(priv);\n\n[Severity: High]\ninline review content\n\n> \treturn -EAGAIN;\n\n[Severity: High]\nThis problem wasn't introduced by this patch, but the retry path also leaks the reference.",
            Some(&findings),
            "summary",
        )
        .await?;
        let mut rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p3_id],
            )
            .await?;
        let body: String = rows.next().await?.expect("expected an email").get(0)?;
        let expected_head = "\
Thank you for your contribution! Sashiko AI review found 1 potential
issue to consider:
- [High] mm: out_unlock frees priv->buf twice on the foo_hw_init() error
  path
It also noticed 1 related pre-existing issue this patch does not
introduce:
- [High] mm: refcount leak on the retry path of foo_alloc()
--

> +ret = foo_hw_init(priv);

[Severity: High]
inline review content

> \treturn -EAGAIN;

[Severity: High]
This problem wasn't introduced by this patch, but the retry path also leaks the reference.

-- ";
        assert!(body.starts_with(expected_head), "{body}");

        // When the related disclosure links to a canonical bug in the database
        // and the inline review already carries prior-version footnotes [1]..[4],
        // the related bug is numbered [5] in the header bullet, in the opening
        // sentence of the inline pre-existing comment, and at the end of the
        // review after [4].
        db.execute(
            "INSERT INTO bugs (id, bugid, title, lifecycle_status, pipeline_state, reporter,
                               reported_at, created_at, updated_at)
             VALUES (77, 'linux-7f9a2c4b-3e1d-4a80-9b5c-1d2e3f4a5b6c', 'leak', 'open', 'succeeded', 'r', 0, 0, 0)",
            (),
        )
        .await?;
        db.create_message(
            "msg_id_p4",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject 4",
            1000,
            "Body",
            "to@example.com",
            "",
            None,
            None,
        )
        .await?;
        let p4_id = db.create_patch(ps_id, "msg_id_p4", 3, "diff").await?;
        db.reserve_preexisting_disclosures(
            "msg_id_p4",
            &[NewPreexistingDisclosure {
                fingerprint: "fp4".to_string(),
                problem: "mm: refcount leak on the retry path of foo_alloc()".to_string(),
                severity: Severity::High,
                relation: DisclosureRelation::SameCode,
                locations_json: "[]".to_string(),
                bug_key_json: "{}".to_string(),
                report_text: "This isn't a bug introduced by this patch, but the same missing unlock [BUG_REF] exists a few lines below the path you fixed:\n\n> \treturn -EINVAL;".to_string(),
                files: vec!["mm/baz.c".to_string()],
                bug_id: Some(77),
                bugid: Some("linux-7f9a2c4b-3e1d-4a80-9b5c-1d2e3f4a5b6c".to_string()),
            }],
            |_, _| false,
        )
        .await?;
        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p4_id,
            "msg_id_p4",
            "msg_id_1",
            3,
            "> \treturn -EINVAL;\n\n[Severity: High]\nThis isn't a bug introduced by this patch, but the same missing unlock\n[BUG_REF] exists a few lines below the path you fixed.\n\n> +ret = foo_hw_init(priv);\n\n[Severity: High]\ninline review content (previously raised in v1 [4]).\n\n[4] https://lore.kernel.org/all/prior@example.com/",
            Some(&findings),
            "summary",
        )
        .await?;
        let mut rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p4_id],
            )
            .await?;
        let body4: String = rows.next().await?.expect("expected an email").get(0)?;
        let expected_body4 = "\
Thank you for your contribution! Sashiko AI review found 1 potential
issue to consider:
- [High] mm: out_unlock frees priv->buf twice on the foo_hw_init() error
  path
It also noticed 1 related pre-existing issue this patch does not
introduce:
- [High] mm: refcount leak on the retry path of foo_alloc() [5]
--

> \treturn -EINVAL;

[Severity: High]
This isn't a bug introduced by this patch, but the same missing unlock
[5] exists a few lines below the path you fixed.

> +ret = foo_hw_init(priv);

[Severity: High]
inline review content (previously raised in v1 [4]).

[4] https://lore.kernel.org/all/prior@example.com/
[5] https://sashiko.dev/#/bug/linux-7f9a2c4b-3e1d-4a80-9b5c-1d2e3f4a5b6c

-- ";
        assert!(body4.starts_with(expected_body4), "{body4}");
        Ok(())
    }

    #[tokio::test]
    async fn test_queue_notifications_split_summary() -> Result<()> {
        let temp_dir = tempdir()?;
        let policy_path = temp_dir.path().join("email_policy.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            mute_all = false
            reply_to = ["author", "list", "recipients"]
            "#,
        )?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("localhost".to_string()),
            port: Some(25),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "bot@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false, // We want 'Pending' status to be able to query it easily if needed, or just query it anyway.
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db.create_thread("msg_id_1", "Subject", 1000).await?;
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject",
            1000,
            "Body with ---\nSigned-off-by: Author <author@example.com>",
            "to@example.com",
            "cc@example.com",
            None,
            None,
        )
        .await?;

        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id_1", "Subject", "Author", 1000, 1, 1, "", "", None, 1,
                None, false, None, None,
            )
            .await?
            .unwrap();

        let p_id_1 = db.create_patch(ps_id, "msg_id_p1", 1, "diff").await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(56)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(
                crate::baseline::BaselineRegistry::new(Path::new("."), None, None).unwrap(),
            ),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        // Scenario 1: Mixed findings
        let findings_mixed = vec![
            json!({
                "problem": "New High issue",
                "severity": "High",
                "preexisting": false
            }),
            json!({
                "problem": "Medium issue",
                "severity": "Medium",
                "preexisting": true
            }),
            json!({
                "problem": "New Low issue",
                "severity": "Low",
                "preexisting": false
            }),
        ];

        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id_1,
            "msg_id_p1",
            "msg_id_1",
            1, // index
            "inline review content",
            Some(&findings_mixed),
            "summary",
        )
        .await?;

        // Verify Scenario 1
        let mut rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_1],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let body: String = row.get(0)?;
        let expected_mixed_body = "\
Thank you for your contribution! Sashiko AI review found 2 potential
issues to consider:
- [High] New High issue
- [Low] New Low issue
--

inline review content\n\n-- \nSashiko AI review · https://sashiko.dev/#/patchset/msg_id_1?part=1";
        assert_eq!(body, expected_mixed_body);

        // Setup for Scenario 2: Only New
        db.create_message(
            "msg_id_p2",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject 2",
            1000,
            "Body 2",
            "to@example.com",
            "cc@example.com",
            None,
            None,
        )
        .await?;
        let p_id_2 = db.create_patch(ps_id, "msg_id_p2", 2, "diff").await?;

        let findings_new_only = vec![
            json!({
                "problem": "New High issue",
                "severity": "High",
                "preexisting": false
            }),
            json!({
                "problem": "New Low issue",
                "severity": "Low",
                "preexisting": false
            }),
        ];

        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id_2,
            "msg_id_p2",
            "msg_id_1",
            2, // index
            "inline review content 2",
            Some(&findings_new_only),
            "summary",
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_2],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let body: String = row.get(0)?;
        let expected_new_only_body = "\
Thank you for your contribution! Sashiko AI review found 2 potential
issues to consider:
- [High] New High issue
- [Low] New Low issue
--

inline review content 2\n\n-- \nSashiko AI review · https://sashiko.dev/#/patchset/msg_id_1?part=2";
        assert_eq!(body, expected_new_only_body);

        // Setup for Scenario 3: Only Pre-existing
        db.create_message(
            "msg_id_p3",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject 3",
            1000,
            "Body 3",
            "to@example.com",
            "cc@example.com",
            None,
            None,
        )
        .await?;
        let p_id_3 = db.create_patch(ps_id, "msg_id_p3", 3, "diff").await?;

        let findings_only = vec![json!({
            "problem": "Medium issue",
            "severity": "Medium",
            "preexisting": true
        })];

        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id_3,
            "msg_id_p3",
            "msg_id_1",
            3, // index
            "inline review content 3",
            Some(&findings_only),
            "summary",
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT status, body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_3],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let status: String = row.get(0)?;
        let body: String = row.get(1)?;
        assert_eq!(status, "Skipped");
        assert_eq!(body, "Skipped due to no findings");

        // Setup for Scenario 4: Linked newly discovered preexisting bug with slug
        let rev_id = db
            .create_review(ps_id, Some(p_id_3), "provider", "model", None, None)
            .await?;
        let bug_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-deadbeef".to_string(),
                title: " High UAF in cleanup".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 1000,
                discovered_in_patchset_id: Some(ps_id),
                discovered_in_patch_id: Some(p_id_3),
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers("net")],
            })
            .await?;
        db.add_bug_enrichment(
            bug_id,
            &crate::db::NewBugEnrichment {
                kind: "severity_calibration".to_string(),
                tool: "sashiko".to_string(),
                model: None,
                author: None,
                created_at: 1000,
                content: Some("Reasoning".to_string()),
                data_json: Some(serde_json::json!({
                    "severity": "High",
                    "severity_int": 3,
                })),
                ..Default::default()
            },
        )
        .await?;
        db.link_review_to_bug(rev_id, bug_id, true).await?;

        db.create_message(
            "msg_id_p4",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject 4",
            1000,
            "Body 4",
            "to@example.com",
            "cc@example.com",
            None,
            None,
        )
        .await?;
        let p_id_4 = db.create_patch(ps_id, "msg_id_p4", 4, "diff").await?;

        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            Some(rev_id),
            p_id_4,
            "msg_id_p4",
            "msg_id_1",
            4,
            "inline review content 4",
            Some(&findings_new_only),
            "summary",
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_4],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let body: String = row.get(0)?;
        let expected_scenario_4 = "\
Thank you for your contribution! Sashiko AI review found 2 potential
issues to consider:
- [High] New High issue
- [Low] New Low issue
--

inline review content 4\n\n-- \nSashiko AI review · https://sashiko.dev/#/patchset/msg_id_1?part=4";
        assert_eq!(body, expected_scenario_4);

        Ok(())
    }

    #[tokio::test]
    async fn test_queue_notifications_email_references() -> Result<()> {
        let temp_dir = tempdir()?;
        let policy_path = temp_dir.path().join("email_policy.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            mute_all = false
            reply_to = ["author", "list", "recipients"]
            "#,
        )?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("localhost".to_string()),
            port: Some(25),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "bot@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db.create_thread("msg_id_1", "Subject", 1000).await?;

        // 1. Scenario A: Parent has no references (NULL in DB)
        db.create_message(
            "msg_id_p1",
            thread_id,
            None,
            "Author <author@example.com>",
            "Subject 1",
            1000,
            "Body 1",
            "to@example.com",
            "cc@example.com",
            None,
            None,
        )
        .await?;

        let ps_id = db
            .create_patchset(
                thread_id, None, "msg_id_1", "Subject", "Author", 1000, 1, 1, "", "", None, 1,
                None, false, None, None,
            )
            .await?
            .unwrap();

        let p_id_1 = db.create_patch(ps_id, "msg_id_p1", 1, "diff").await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(56)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(
                crate::baseline::BaselineRegistry::new(Path::new("."), None, None).unwrap(),
            ),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id_1,
            "msg_id_p1",
            "msg_id_1",
            1,
            "inline review content 1",
            None,
            "summary 1",
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT in_reply_to, references_hdr FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_1],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let in_reply_to: String = row.get(0)?;
        let references_hdr: String = row.get(1)?;
        assert_eq!(in_reply_to, "msg_id_p1");
        assert_eq!(references_hdr, "msg_id_p1");

        // 2. Scenario B: Parent has existing references (standard references chain)
        db.create_message_with_references(
            "msg_id_p2",
            thread_id,
            Some("msg_id_1"),
            "Author <author@example.com>",
            "Subject 2",
            1001,
            "Body 2",
            "to@example.com",
            "cc@example.com",
            None,
            None,
            Some("msg_id_1"),
        )
        .await?;

        let p_id_2 = db.create_patch(ps_id, "msg_id_p2", 2, "diff").await?;

        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id_2,
            "msg_id_p2",
            "msg_id_1",
            2,
            "inline review content 2",
            None,
            "summary 2",
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT in_reply_to, references_hdr FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_2],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let in_reply_to: String = row.get(0)?;
        let references_hdr: String = row.get(1)?;
        assert_eq!(in_reply_to, "msg_id_p2");
        assert_eq!(references_hdr, "msg_id_1 msg_id_p2");

        Ok(())
    }

    #[tokio::test]
    async fn test_queue_notifications_positive_review_author() -> Result<()> {
        let temp_dir = tempdir()?;
        let policy_path = temp_dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            mute_all = false
            reply_to = ["author", "list", "recipients"]
            positive_review = "author"
            cc = ["maintainer@example.com"]
            "#,
        )?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("localhost".to_string()),
            port: Some(25),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "bot@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db.create_thread("msg_pos_root", "Subject", 1000).await?;

        // Case 1: Clean patch (0 issues) from external author -> sends positive review
        // only to the author, with empty Cc.
        db.create_message(
            "msg_pos_1",
            thread_id,
            None,
            "Author <author@example.com>",
            "[PATCH] clean patch",
            1000,
            "Commit body\n\nSigned-off-by: Author <author@example.com>\n---\ndiff",
            "netdev@vger.kernel.org",
            "reviewer@example.com",
            None,
            None,
        )
        .await?;

        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "msg_pos_root",
                "[PATCH] clean patch",
                "Author <author@example.com>",
                1000,
                1,
                1,
                "",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();

        let p_id_1 = db.create_patch(ps_id, "msg_pos_1", 1, "diff").await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(56)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(
                crate::baseline::BaselineRegistry::new(Path::new("."), None, None).unwrap(),
            ),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        let empty_findings = Vec::new();
        Reviewer::queue_notifications(
            &ctx,
            ps_id,
            None,
            p_id_1,
            "msg_pos_1",
            "msg_pos_root",
            1,
            "",
            Some(&empty_findings),
            "No issues found",
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT status, to_addresses, cc_addresses, body FROM email_outbox WHERE patch_id = ?",
                libsql::params![p_id_1],
            )
            .await?;
        let row = rows.next().await?.expect("Expected email in outbox");
        let status: String = row.get(0)?;
        let to_addrs: String = row.get(1)?;
        let cc_addrs: String = row.get(2)?;
        let body: String = row.get(3)?;
        assert_eq!(status, "Pending");
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&to_addrs)?,
            vec!["Author <author@example.com>".to_string()]
        );
        assert!(serde_json::from_str::<Vec<String>>(&cc_addrs)?.is_empty());
        assert!(body.contains("Sashiko has reviewed this patch and found no issues.\n"));
        assert!(!body.contains("It looks great!"));

        Ok(())
    }

    #[test]
    fn test_default_worker_command() -> Result<()> {
        let cmd = default_worker_command()?;
        let program = cmd.as_std().get_program().to_string_lossy().to_string();
        assert!(program.contains("sashiko") || program == "cargo");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(args.contains(&"worker".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn supervised_review_fails_on_panic_but_not_benchmark_shutdown() -> Result<()> {
        use crate::worker::review_jobs;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db.create_thread("msg_id_panic", "Subject", 1000).await?;
        db.create_message(
            "msg_id_panic_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "msg_id_panic",
                "Subject",
                "Author",
                1000,
                1,
                1,
                "",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.create_patch(ps_id, "msg_id_panic_p1", 1, "diff --git a/a b/a\n")
            .await?;

        assert!(db.claim_patchset_for_review(ps_id).await?);
        assert_eq!(
            db.get_patchset_status(ps_id).await?.as_deref(),
            Some(ReviewStatus::InReview.as_str())
        );

        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await?;
        assert_eq!(semaphore.available_permits(), 0);

        let tasks = TaskTracker::new();
        let handle = Reviewer::spawn_supervised_patchset_review(
            &tasks,
            CancellationToken::new(),
            db.clone(),
            permit,
            ps_id,
            async move {
                panic!("simulated worker panic");
            },
        );
        handle.await?;

        assert_eq!(
            db.get_patchset_status(ps_id).await?.as_deref(),
            Some(ReviewStatus::Failed.as_str())
        );
        assert_eq!(semaphore.available_permits(), 1);

        db.rerun_patchset(ps_id).await?;
        assert!(db.claim_patchset_for_review(ps_id).await?);
        let dir = tempdir()?;
        run_git(dir.path(), &["init", "--quiet"])?;
        settings.git.repository_path = dir.path().to_string_lossy().into_owned();
        settings.ai.provider = "codex-cli".into();
        for interrupt in [false, true] {
            let reviewer = Reviewer::new(db.clone(), settings.clone()).await;
            // The claim above represents a job started after startup recovery.
            reviewer.initialized.store(true, Ordering::SeqCst);
            let (started, running) = tokio::sync::oneshot::channel();
            let handle = Reviewer::spawn_supervised_patchset_review(
                &reviewer.review_tasks,
                reviewer.stopping.clone(),
                db.clone(),
                semaphore.clone().acquire_owned().await?,
                ps_id,
                async move {
                    let _ = started.send(());
                    std::future::pending::<()>().await;
                },
            );
            running.await?;
            if interrupt {
                let stop = tokio::sync::watch::Sender::new(false);
                let cleanup = review_jobs::TEST_STOP.scope(stop.clone(), async {
                    let mut command = Box::pin(reviewer.run_until(std::future::pending()));
                    assert!(futures_util::poll!(&mut command).is_pending());
                    drop(command);
                    assert_eq!(stop.receiver_count(), 1);
                    review_jobs::shutdown().await;
                });
                tokio::time::timeout(Duration::from_secs(2), cleanup).await?;
                // Provider cleanup starts here, without joining the review.
                assert_eq!(stop.receiver_count(), 0);
                assert_eq!(semaphore.available_permits(), 1);
            } else {
                let err = reviewer
                    .run_until(async { anyhow::bail!("progress query failed") })
                    .await
                    .unwrap_err();
                assert_eq!(err.to_string(), "progress query failed");
                assert_eq!(semaphore.available_permits(), 1);
            }
            tokio::time::timeout(Duration::from_secs(2), handle).await??;
            assert_eq!(
                db.get_patchset_status(ps_id).await?.as_deref(),
                Some(ReviewStatus::InReview.as_str())
            );
            assert_eq!(semaphore.available_permits(), 1);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_review_patchset_task_marks_failed_on_baseline_db_error() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db.create_thread("msg_id_base_err", "Subject", 1000).await?;
        db.create_message(
            "msg_id_base_err_p1",
            thread_id,
            None,
            "Author",
            "Subject",
            1000,
            "Body",
            "",
            "",
            None,
            None,
        )
        .await?;
        let baseline_id = db
            .create_baseline(
                None,
                Some("main"),
                Some("0123456789abcdef0123456789abcdef01234567"),
            )
            .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "msg_id_base_err",
                "Subject",
                "Author",
                1000,
                1,
                1,
                "",
                "",
                None,
                1,
                Some(baseline_id),
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.create_patch(ps_id, "msg_id_base_err_p1", 1, "diff --git a/a b/a\n")
            .await?;

        let mut patchsets = db.get_pending_patchsets(10).await?;
        assert_eq!(patchsets.len(), 1);
        let patchset = patchsets.pop().unwrap();
        assert_eq!(patchset.baseline_id, Some(baseline_id));

        // Corrupt the baseline row's column type so get_baseline_commit fails with a DB error
        // instead of returning Ok(Some(...)) or Ok(None).
        db.conn
            .execute(
                "UPDATE baselines SET last_known_commit = X'deadbeef' WHERE id = ?",
                libsql::params![baseline_id],
            )
            .await?;
        assert!(db.get_baseline_commit(baseline_id).await.is_err());

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(crate::baseline::BaselineRegistry::new(
                Path::new("."),
                None,
                None,
            )?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        Reviewer::review_patchset_task(ctx, patchset).await;

        // Must be marked Failed (not FailedToApply from falling back to heuristic candidates).
        assert_eq!(
            db.get_patchset_status(ps_id).await?.as_deref(),
            Some(ReviewStatus::Failed.as_str())
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_process_patch_review_recovers_missing_notifications_for_completed_review()
    -> Result<()> {
        let temp_dir = tempdir()?;
        let policy_path = temp_dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            mute_all = false
            reply_to = ["author"]
            "#,
        )?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("localhost".to_string()),
            port: Some(25),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "bot@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db
            .create_thread("msg_recover_root", "Subject", 1000)
            .await?;
        db.create_message(
            "msg_recover_p1",
            thread_id,
            None,
            "Author <author@example.com>",
            "[PATCH] recover notification",
            1000,
            "Body\n---\ndiff --git a/foo.c b/foo.c\n",
            "netdev@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "msg_recover_root",
                "[PATCH] recover notification",
                "Author <author@example.com>",
                1000,
                1,
                1,
                "netdev@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        let patch_id = db
            .create_patch(ps_id, "msg_recover_p1", 1, "diff --git a/foo.c b/foo.c\n")
            .await?;

        // Simulate a review that completed in the DB before notification queueing
        // or patch status update succeeded.
        let review_id = db
            .create_review(ps_id, Some(patch_id), "mock", "mock", None, None)
            .await?;
        db.create_finding(Finding {
            review_id,
            severity: Severity::High,
            severity_explanation: Some("use-after-free".to_string()),
            problem: "UAF on error path".to_string(),
            preexisting: Some(false),
            locations: None,
        })
        .await?;
        db.complete_review(
            review_id,
            ReviewStatus::Reviewed.as_str(),
            "Review completed successfully.",
            Some("Found 1 issue"),
            None,
            Some("Inline review body for UAF"),
            None,
        )
        .await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(FailingProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        let payload = json!({
            "message_id": "msg_recover_root",
            "patches": [{
                "index": 1,
                "message_id": "msg_recover_p1",
            }]
        });

        let res = Reviewer::process_patch_review(
            &ctx,
            ps_id,
            patch_id,
            1,
            "HEAD",
            None,
            &payload,
            None,
            None,
            None,
            "diff --git a/foo.c b/foo.c\n",
            None,
        )
        .await?;
        assert!(matches!(res, PatchResult::Success));

        let mut eo_rows = db
            .conn
            .query(
                "SELECT status, body FROM email_outbox WHERE patch_id = ?",
                libsql::params![patch_id],
            )
            .await?;
        let eo_row = eo_rows
            .next()
            .await?
            .expect("Expected recovered email outbox entry");
        let eo_status: String = eo_row.get(0)?;
        let eo_body: String = eo_row.get(1)?;
        assert_eq!(eo_status, "Pending");
        assert!(eo_body.contains("Inline review body for UAF"));

        let mut p_rows = db
            .conn
            .query(
                "SELECT status FROM patches WHERE id = ?",
                libsql::params![patch_id],
            )
            .await?;
        let patch_status: String = p_rows.next().await?.unwrap().get(0)?;
        assert_eq!(patch_status, "Reviewed");

        Ok(())
    }

    #[tokio::test]
    async fn test_process_patch_review_propagates_claim_db_error_instead_of_cancelling()
    -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let thread_id = db
            .create_thread("msg_claim_err_root", "Claim DB Error", 1000)
            .await?;
        db.create_message(
            "msg_claim_err_p1",
            thread_id,
            None,
            "Author <author@example.com>",
            "[PATCH] claim db error",
            1000,
            "Body\n---\ndiff --git a/foo.c b/foo.c\n",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "msg_claim_err_root",
                "[PATCH] claim db error",
                "Author <author@example.com>",
                1000,
                1,
                1,
                "",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        let patch_id = db
            .create_patch(ps_id, "msg_claim_err_p1", 1, "diff --git a/foo.c b/foo.c\n")
            .await?;

        let generation = db
            .enter_patchset_review_with_gen(ps_id)
            .await?
            .expect("expected active claim generation");
        let claimed_db = Arc::new(db.with_patchset_claim(ps_id, generation));
        let orphan_rev_id = claimed_db
            .claim_or_create_in_review(ps_id, Some(patch_id), "mock", "mock", None, None)
            .await?;

        // Force is_patchset_claim_active to fail with a SQLite read error.
        db.conn
            .execute("ALTER TABLE meta RENAME TO meta_broken", ())
            .await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: claimed_db.clone(),
            settings,
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(FailingProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        let payload = json!({
            "message_id": "msg_claim_err_root",
            "patches": [{
                "index": 1,
                "message_id": "msg_claim_err_p1",
            }]
        });

        let res = Reviewer::process_patch_review(
            &ctx,
            ps_id,
            patch_id,
            1,
            "HEAD",
            None,
            &payload,
            None,
            None,
            None,
            "diff --git a/foo.c b/foo.c\n",
            None,
        )
        .await;
        assert!(
            res.is_err(),
            "DB read error on claim check must return Err, not Ok(PatchResult::Cancelled)"
        );

        let mut p_rows = db
            .conn
            .query(
                "SELECT status FROM patches WHERE id = ?",
                libsql::params![patch_id],
            )
            .await?;
        let patch_status: Option<String> = p_rows.next().await?.unwrap().get(0)?;
        assert_ne!(patch_status.as_deref(), Some("Cancelled"));

        // Restore meta table and verify mark_patchset_failed_unless_cancelled
        // fails orphaned In Review rows, marks the patchset Failed, and removes
        // the active generation marker.
        db.conn
            .execute("ALTER TABLE meta_broken RENAME TO meta", ())
            .await?;
        let reason = "Review task terminated abnormally: task 7 panicked with message \"boom\"";
        Reviewer::mark_patchset_failed_unless_cancelled(&claimed_db, ps_id, reason).await;

        assert_eq!(
            db.get_patchset_status(ps_id).await?.as_deref(),
            Some(ReviewStatus::Failed.as_str())
        );
        let mut ps_rows = db
            .conn
            .query(
                "SELECT failed_reason FROM patchsets WHERE id = ?",
                libsql::params![ps_id],
            )
            .await?;
        assert_eq!(
            ps_rows
                .next()
                .await?
                .unwrap()
                .get::<Option<String>>(0)?
                .as_deref(),
            Some(reason)
        );
        drop(ps_rows);
        let mut rev_rows = db
            .conn
            .query(
                "SELECT status, result_description FROM reviews WHERE id = ?",
                libsql::params![orphan_rev_id],
            )
            .await?;
        let rev_row = rev_rows.next().await?.unwrap();
        assert_eq!(rev_row.get::<String>(0)?, "Failed");
        assert_eq!(rev_row.get::<Option<String>>(1)?.as_deref(), Some(reason));
        drop(rev_row);
        let mut meta_rows = db
            .conn
            .query(
                "SELECT 1 FROM meta WHERE key = 'patchset_active_gen:' || CAST(? AS TEXT)",
                libsql::params![ps_id],
            )
            .await?;
        assert!(meta_rows.next().await?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn test_queue_forge_pr_comment_uses_latest_rerun_reviews() -> Result<()> {
        let temp_dir = tempdir()?;
        let repo = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        run_git(&repo, &["init", "-q"])?;

        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.git.repository_path = repo.to_string_lossy().into_owned();
        settings.forge.post_mode = crate::settings::ForgePostMode::Live;

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let root_msg_id = "pr-77-aaa..bbb@sashiko.local";
        let commit_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let thread_id = db
            .create_thread(root_msg_id, "[PR #77 v1] fix rerun", 1000)
            .await?;
        db.create_message(
            root_msg_id,
            thread_id,
            None,
            "Test Author <author@example.com>",
            "[PR #77 v1] fix rerun",
            1000,
            "PR description.",
            "",
            "",
            None,
            None,
        )
        .await?;
        db.create_message(
            commit_sha,
            thread_id,
            Some(root_msg_id),
            "Test Author <author@example.com>",
            "fix: first commit",
            1001,
            "Commit body.",
            "",
            "",
            None,
            None,
        )
        .await?;

        let ps_id = db
            .create_patchset(
                thread_id,
                Some(root_msg_id),
                root_msg_id,
                "[PR #77 v1] fix rerun",
                "Test Author <author@example.com>",
                1000,
                1,
                1,
                "",
                "",
                Some(1),
                0,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.update_patchset_mr_metadata(
            ps_id,
            Some("https://github.com/org/repo/pull/77"),
            Some("fix rerun"),
            Some(77),
            Some("repo-77"),
        )
        .await?;
        let patch_id = db
            .create_patch(ps_id, commit_sha, 1, "diff --git a/a.rs b/a.rs")
            .await?;

        let mut pending = db.get_pending_patchsets(10).await?;
        assert_eq!(pending.len(), 1);
        let patchset = pending.pop().unwrap();
        let diffs = db.get_patch_diffs(ps_id).await?;

        // Older run (run 1) reviews
        let old_patch_rev = db
            .create_review(ps_id, Some(patch_id), "gemini", "pro", None, None)
            .await?;
        db.complete_review(
            old_patch_rev,
            "Reviewed",
            "ok",
            Some("STALE_PATCH_SUMMARY"),
            None,
            Some("STALE_PATCH_INLINE_FINDING"),
            None,
        )
        .await?;

        // Newer rerun (run 2) reviews
        let new_patch_rev = db
            .create_review(ps_id, Some(patch_id), "gemini", "pro", None, None)
            .await?;
        db.complete_review(
            new_patch_rev,
            "Reviewed",
            "ok",
            Some("FRESH_PATCH_SUMMARY"),
            None,
            Some("FRESH_PATCH_INLINE_FINDING"),
            None,
        )
        .await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(BaselineRegistry::new(&repo, None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 2,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        Reviewer::queue_forge_pr_comment(&ctx.db, &ctx.settings, &patchset, &diffs).await?;

        let outbox = db
            .lock_pending_forge_outbox("github")
            .await?
            .expect("expected pending forge outbox comment");
        assert!(
            outbox.body.contains("FRESH_PATCH_INLINE_FINDING"),
            "missing fresh patch finding: {}",
            outbox.body
        );
        assert!(!outbox.body.contains("STALE_PATCH_INLINE_FINDING"));

        Ok(())
    }

    #[tokio::test]
    async fn test_queue_forge_pr_comment_handles_partial_failure_and_skipped_patches() -> Result<()>
    {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.forge.post_mode = crate::settings::ForgePostMode::Live;

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let sha1 = "1111111111111111111111111111111111111111";
        let sha2 = "2222222222222222222222222222222222222222";
        let sha3 = "3333333333333333333333333333333333333333";

        let thread_id = db
            .create_thread("mr-733-base..head", "#733: PR", 1000)
            .await?;
        for (sha, subj) in [
            (sha1, "commit 1 with finding"),
            (sha2, "commit 2 failed"),
            (sha3, "commit 3 skipped"),
        ] {
            db.create_message(
                sha, thread_id, None, "Author", subj, 1000, "Body", "", "", None, None,
            )
            .await?;
        }

        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "mr-733-base..head",
                "#733: PR",
                "Author",
                1000,
                3,
                3,
                "",
                "",
                None,
                3,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.conn
            .execute(
                "UPDATE patchsets SET mr_url = ?, mr_number = ?, slug = ? WHERE id = ?",
                libsql::params![
                    "https://github.com/sashiko-dev/sashiko/pull/733",
                    733i64,
                    "sashiko-733",
                    ps_id,
                ],
            )
            .await?;

        let p1 = db
            .create_patch(ps_id, sha1, 1, "diff --git a/a b/a\n")
            .await?;
        let p2 = db
            .create_patch(ps_id, sha2, 2, "diff --git a/b b/b\n")
            .await?;
        let p3 = db
            .create_patch(ps_id, sha3, 3, "diff --git a/c b/c\n")
            .await?;

        let r1 = db
            .create_review(ps_id, Some(p1), "gemini", "test-model", None, None)
            .await?;
        db.complete_review(
            r1,
            ReviewStatus::Reviewed.as_str(),
            "Found 1 issue",
            Some("Commit 1 summary"),
            None,
            Some("Severity: HIGH\nMissing validation on webhook URL."),
            None,
        )
        .await?;
        db.update_patch_status(p1, "Reviewed").await?;
        db.update_patch_status(p2, "Failed").await?;
        // Simulate an ignore_files skip recorded in reviews with a non-terminal
        // patches.status ('Pending') still present on the patch row.
        db.update_patch_status(p3, "Pending").await?;
        let r3 = db
            .create_review(ps_id, Some(p3), "gemini", "test-model", None, None)
            .await?;
        db.complete_review(
            r3,
            ReviewStatus::Skipped.as_str(),
            "Skipped: touches only ignored files",
            None,
            None,
            None,
            None,
        )
        .await?;

        let patchsets = db.get_pending_patchsets(10).await?;
        let patchset = patchsets.into_iter().find(|p| p.id == ps_id).unwrap();
        let diffs = db.get_patch_diffs(ps_id).await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings,
            baseline_registry: Arc::new(crate::baseline::BaselineRegistry::new(
                Path::new("."),
                None,
                None,
            )?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        db.update_patchset_status(ps_id, ReviewStatus::Failed.as_str())
            .await?;
        Reviewer::queue_forge_pr_comment(&ctx.db, &ctx.settings, &patchset, &diffs).await?;

        let claimed = db
            .lock_pending_forge_outbox("github")
            .await?
            .expect("partial-failure PR review must queue forge outbox comment");
        assert!(crate::forge::is_incomplete_pr_review_comment(&claimed.body));
        assert!(
            claimed
                .body
                .contains("1 of 3 commits failed to complete review (`2/3`)."),
            "Skipped commit 3/3 must not be counted as failed: {}",
            claimed.body
        );
        assert!(claimed.body.contains("Missing validation on webhook URL."));
        db.mark_forge_outbox_sent(claimed.id).await?;

        // Simulate retrying commit 2 cleanly while the patchset still ends up
        // Failed without any commit attributable to the failure: the comment
        // must still carry the incomplete-review banner.
        let r2 = db
            .create_review(ps_id, Some(p2), "gemini", "test-model", None, None)
            .await?;
        db.complete_review(
            r2,
            ReviewStatus::Reviewed.as_str(),
            "Clean",
            None,
            None,
            Some("No issues found."),
            None,
        )
        .await?;
        db.update_patch_status(p2, "Reviewed").await?;
        db.update_patchset_status(ps_id, ReviewStatus::Failed.as_str())
            .await?;
        Reviewer::queue_forge_pr_comment(&ctx.db, &ctx.settings, &patchset, &diffs).await?;

        db.update_patchset_status(ps_id, ReviewStatus::Reviewed.as_str())
            .await?;

        Reviewer::queue_forge_pr_comment(&ctx.db, &ctx.settings, &patchset, &diffs).await?;
        let upgraded = db
            .lock_pending_forge_outbox("github")
            .await?
            .expect("completed re-run should upgrade prior incomplete outbox entry");
        assert!(!crate::forge::is_incomplete_pr_review_comment(
            &upgraded.body
        ));
        assert!(upgraded.body.contains("Missing validation on webhook URL."));
        db.set_forge_outbox_retry_at(upgraded.id, 0, "transient HTTP 502")
            .await?;

        // If the patchset is cancelled while an outbox entry is Pending and then
        // rerun, the Cancelled outbox row must not block the rerun from queueing
        // a new PR review comment.
        db.update_patchset_status(ps_id, ReviewStatus::Pending.as_str())
            .await?;
        assert!(db.cancel_patchset(ps_id, true).await?);
        db.rerun_patchset(ps_id).await?;
        // Simulate commit 2 failing on a rerun even though r2 ('Reviewed') exists.
        db.update_patch_status(p2, "Failed").await?;
        db.update_patchset_status(ps_id, ReviewStatus::Failed.as_str())
            .await?;
        Reviewer::queue_forge_pr_comment(&ctx.db, &ctx.settings, &patchset, &diffs).await?;
        let rerun_claimed = db
            .lock_pending_forge_outbox("github")
            .await?
            .expect("rerun after cancel must queue forge outbox comment");
        assert!(crate::forge::is_incomplete_pr_review_comment(
            &rerun_claimed.body
        ));

        Ok(())
    }

    #[tokio::test]
    async fn test_contain_patch_panic_fails_only_that_patch() -> Result<()> {
        let settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Database::new(&settings).await?;
        db.migrate().await?;

        let root = "<contain-panic@example.com>";
        let thread_id = db
            .create_thread(root, "[PATCH] contain panic", 1000)
            .await?;
        db.create_message(
            root,
            thread_id,
            None,
            "Test Author <author@example.com>",
            "[PATCH] contain panic",
            1000,
            "Body.",
            "",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                Some(root),
                root,
                "[PATCH] contain panic",
                "Test Author <author@example.com>",
                1000,
                1,
                1,
                "",
                "",
                Some(1),
                0,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        let patch_id = db
            .create_patch(ps_id, root, 1, "diff --git a/a b/a")
            .await?;
        db.update_patch_status(patch_id, "applied").await?;

        let ok = Reviewer::contain_patch_panic(&db, ps_id, patch_id, 1, async {
            Ok(PatchResult::Success)
        })
        .await?;
        assert!(matches!(ok, PatchResult::Success));
        assert_eq!(
            db.get_patch_statuses_for_patchset(ps_id)
                .await?
                .get(&patch_id),
            Some(&"applied".to_string())
        );

        let Err(err) = Reviewer::contain_patch_panic(&db, ps_id, patch_id, 1, async {
            panic!("bug row vanished");
        })
        .await
        else {
            panic!("a panicking review must surface as an error");
        };
        assert!(err.to_string().contains("bug row vanished"), "{err}");
        assert_eq!(
            db.get_patch_statuses_for_patchset(ps_id)
                .await?
                .get(&patch_id),
            Some(&ReviewStatus::Failed.as_str().to_string())
        );

        let review_row = |id: i64| {
            let db = &db;
            async move {
                let mut rows = db
                    .conn
                    .query(
                        "SELECT status, result_description FROM reviews WHERE id = ?",
                        libsql::params![id],
                    )
                    .await?;
                let row = rows.next().await?.expect("review row");
                Ok::<_, anyhow::Error>((row.get::<String>(0)?, row.get::<Option<String>>(1)?))
            }
        };

        // A panic mid-review fails the in-flight row with the panic message.
        let in_flight = db
            .create_review(ps_id, Some(patch_id), "gemini", "pro", None, None)
            .await?;
        db.update_review_status(in_flight, ReviewStatus::InReview.as_str(), None)
            .await?;
        let result = Reviewer::contain_patch_panic(&db, ps_id, patch_id, 1, async {
            panic!("mid-review");
        })
        .await;
        assert!(result.is_err());
        let (status, reason) = review_row(in_flight).await?;
        assert_eq!(status, ReviewStatus::Failed.as_str());
        assert_eq!(reason.as_deref(), Some("Review task panicked: mid-review"));
        assert_eq!(
            db.get_patch_statuses_for_patchset(ps_id)
                .await?
                .get(&patch_id),
            Some(&ReviewStatus::Failed.as_str().to_string())
        );

        // A panic after the review completed keeps the review and marks the
        // patch Reviewed, so the result is still shown and posted.
        let completed = db
            .create_review(ps_id, Some(patch_id), "gemini", "pro", None, None)
            .await?;
        db.complete_review(
            completed,
            ReviewStatus::Reviewed.as_str(),
            "Review completed successfully.",
            Some("summary"),
            None,
            Some("inline"),
            None,
        )
        .await?;
        let result = Reviewer::contain_patch_panic(&db, ps_id, patch_id, 1, async {
            panic!("after completion");
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            review_row(completed).await?.0,
            ReviewStatus::Reviewed.as_str()
        );
        assert_eq!(
            db.get_patch_statuses_for_patchset(ps_id)
                .await?
                .get(&patch_id),
            Some(&ReviewStatus::Reviewed.as_str().to_string())
        );
        Ok(())
    }

    #[test]
    fn test_summarize_patch_failures_names_every_failed_patch() {
        let failures = vec![
            "patch 5: Review of patch 1/5 (ID: 9) panicked: boom".to_string(),
            "patch 7: review failed, see its review log".to_string(),
        ];
        assert_eq!(
            summarize_patch_failures(&failures, 9),
            "2 of 9 patch reviews failed: patch 5: Review of patch 1/5 (ID: 9) panicked: boom; \
             patch 7: review failed, see its review log"
        );
        // A crashed worker can add a failure that was never counted as queued.
        assert!(summarize_patch_failures(&failures, 1).starts_with("2 of 2 "));
    }

    #[test]
    fn test_truncate_failed_reason_respects_char_boundaries() {
        let short = "fits";
        assert_eq!(truncate_failed_reason(short), short);

        let long = "\u{4e2d}".repeat(MAX_FAILED_REASON_LEN);
        let truncated = truncate_failed_reason(&long);
        assert!(
            truncated.len() <= MAX_FAILED_REASON_LEN,
            "{}",
            truncated.len()
        );
        assert!(truncated.ends_with("..."));
        assert!(
            truncated
                .trim_end_matches("...")
                .chars()
                .all(|c| c == '\u{4e2d}')
        );
    }

    #[test]
    fn test_classify_worker_stderr_line_routes_levels_and_panics() {
        let context = r#"stage_context {"conversation":"id","stage":"Planning"}"#;
        for log_turns in [false, true] {
            assert_eq!(
                classify_worker_stderr_line(&format!("DEBUG {context}"), log_turns),
                (WorkerStderrLevel::StageContext, context)
            );
            assert_eq!(
                classify_worker_stderr_line("DEBUG other stage_context {}", log_turns).0,
                WorkerStderrLevel::Debug
            );
        }
        assert_eq!(
            classify_worker_stderr_line("ERROR Failed to parse patch", false),
            (WorkerStderrLevel::Error, "Failed to parse patch")
        );
        assert_eq!(
            classify_worker_stderr_line(" WARN Retrying transient AI error", false),
            (WorkerStderrLevel::Warn, "Retrying transient AI error")
        );
        assert_eq!(
            classify_worker_stderr_line(" INFO progress: context turn 1/100", false),
            (WorkerStderrLevel::Debug, "progress: context turn 1/100")
        );
        assert_eq!(
            classify_worker_stderr_line(" INFO === AI REQUEST (turn 1) ===", true),
            (WorkerStderrLevel::Info, "=== AI REQUEST (turn 1) ===")
        );
        assert_eq!(
            classify_worker_stderr_line("  indented continuation line", true),
            (WorkerStderrLevel::Info, "  indented continuation line")
        );
        assert_eq!(
            classify_worker_stderr_line("DEBUG Sending prompt to Claude API", true),
            (WorkerStderrLevel::Debug, "Sending prompt to Claude API")
        );
        assert_eq!(
            classify_worker_stderr_line("TRACE acp_event step=permission", false),
            (WorkerStderrLevel::AcpTrace, "acp_event step=permission")
        );
        assert_eq!(
            classify_worker_stderr_line("TRACE other", false),
            (WorkerStderrLevel::Debug, "other")
        );
        assert_eq!(
            classify_worker_stderr_line("thread 'main' panicked at src/main.rs:10", false),
            (
                WorkerStderrLevel::Error,
                "thread 'main' panicked at src/main.rs:10"
            )
        );
    }

    #[tokio::test]
    async fn test_consolidated_patchset_summary_email_and_per_patch_suppression() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let policy_path = temp_dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            reply_to = []
            positive_review = "none"

            ["linux-usb@vger.kernel.org"]
            reply_to = ["author", "list"]
            positive_review = "all"
            "#,
        )?;

        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(465),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        // Scenario 1: 6-patch series with cover letter: patches 1-4 and 6 clean, patch 5 has 2 findings.
        let thread_id = db
            .create_thread("cover-mixed@example.org", "[PATCH 0/6] usb: refactor", 1000)
            .await?;
        db.create_message(
            "cover-mixed@example.org",
            thread_id,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/6] usb: refactor",
            1000,
            "Cover letter body.\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                Some("cover-mixed@example.org"),
                "cover-mixed@example.org",
                "[PATCH 0/6] usb: refactor",
                "Dev <dev@example.org>",
                1000,
                6,
                0,
                "linux-usb@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.update_patchset_status(ps_id, "Reviewed").await?;

        let mut patch_ids = Vec::new();
        for idx in 1..=6u32 {
            let mid = format!("p{idx}-mixed@example.org");
            db.create_message(
                &mid,
                thread_id,
                Some("cover-mixed@example.org"),
                "Dev <dev@example.org>",
                &format!("[PATCH {idx}/6] usb: part {idx}"),
                1000 + i64::from(idx),
                &format!("Commit {idx}\n\nSigned-off-by: Dev <dev@example.org>\n"),
                "linux-usb@vger.kernel.org",
                "",
                None,
                None,
            )
            .await?;
            let pid = db
                .create_patch(ps_id, &mid, idx, "diff --git a/a b/a\n")
                .await?;
            patch_ids.push(pid);

            let rev_id = db
                .create_review(ps_id, Some(pid), "mock", "model", None, None)
                .await?;
            let inline = if idx == 5 {
                "Inline review for patch 5"
            } else {
                "Looks good"
            };
            db.complete_review(
                rev_id,
                "Reviewed",
                "done",
                Some("done"),
                None,
                Some(inline),
                None,
            )
            .await?;
            if idx == 5 {
                db.create_finding(crate::db::Finding {
                    review_id: rev_id,
                    severity: Severity::High,
                    severity_explanation: None,
                    problem: "Null deref".to_string(),
                    preexisting: Some(false),
                    locations: None,
                })
                .await?;
                db.create_finding(crate::db::Finding {
                    review_id: rev_id,
                    severity: Severity::Medium,
                    severity_explanation: None,
                    problem: "Leak on error".to_string(),
                    preexisting: Some(false),
                    locations: None,
                })
                .await?;
            }
        }

        let ps_row = PatchsetRow {
            id: ps_id,
            subject: Some("[PATCH 0/6] usb: refactor".to_string()),
            status: Some("Reviewed".to_string()),
            thread_id: Some(thread_id),
            author: Some("Dev <dev@example.org>".to_string()),
            date: Some(1000),
            message_id: Some("cover-mixed@example.org".to_string()),
            total_parts: Some(6),
            received_parts: Some(6),
            mailing_lists: vec![],
            subsystems: vec![],
            findings_low: None,
            findings_medium: None,
            findings_high: None,
            findings_critical: None,
            baseline_id: None,
            slug: None,
            failed_reason: None,
            skip_filters: None,
            only_filters: None,
            target_review_count: Some(1),
            model_name: None,
            prompts_git_hash: None,
            baseline_logs: None,
            provider: None,
            embargo_until: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            priority: None,
        };

        Reviewer::queue_patchset_notifications(&ctx, &ps_row).await?;

        // Clean patches (1-4, 6) must be Skipped (not Pending), while patch 5 is Pending.
        for (i, pid) in patch_ids.iter().enumerate() {
            let idx = i + 1;
            let status: String = db
                .conn
                .query(
                    "SELECT status FROM email_outbox WHERE patch_id = ?",
                    libsql::params![*pid],
                )
                .await?
                .next()
                .await?
                .expect("patch outbox row")
                .get(0)?;
            if idx == 5 {
                assert_eq!(status, "Pending", "patch 5 with findings must be Pending");
            } else {
                assert_eq!(
                    status, "Skipped",
                    "clean patch {idx} must be deferred to series summary"
                );
            }
        }

        // Exactly ONE consolidated PatchsetSummary email replying to the cover letter.
        let mut rows = db
            .conn
            .query(
                "SELECT status, in_reply_to, subject, body, to_addresses, cc_addresses
                   FROM email_outbox
                  WHERE patchset_id = ? AND kind = 'patchset_summary'",
                libsql::params![ps_id],
            )
            .await?;
        let row = rows.next().await?.expect("consolidated summary email");
        assert_eq!(row.get::<String>(0)?, "Pending");
        assert_eq!(row.get::<String>(1)?, "cover-mixed@example.org");
        assert_eq!(row.get::<String>(2)?, "Re: [PATCH 0/6] usb: refactor");
        let body: String = row.get(3)?;
        assert!(
            body.contains("- Patches 1-4 and 6: no issues found."),
            "{body}"
        );
        assert!(
            body.contains("- Patch 5 (\"usb: part 5\"): 2 potential issues (1 High, 1 Medium)"),
            "{body}"
        );
        assert!(body.contains("separate reply to patch 5."), "{body}");
        assert!(
            rows.next().await?.is_none(),
            "expected only 1 summary email"
        );

        // Scenario 2: 2-patch series where EVERY patch has issues -> NO summary email.
        let thread2 = db
            .create_thread("cover-allbad@example.org", "[PATCH 0/2] usb: bad", 2000)
            .await?;
        db.create_message(
            "cover-allbad@example.org",
            thread2,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/2] usb: bad",
            2000,
            "Cover\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps2 = db
            .create_patchset(
                thread2,
                Some("cover-allbad@example.org"),
                "cover-allbad@example.org",
                "[PATCH 0/2] usb: bad",
                "Dev <dev@example.org>",
                2000,
                2,
                0,
                "linux-usb@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.update_patchset_status(ps2, "Reviewed").await?;
        for idx in 1..=2u32 {
            let mid = format!("p{idx}-bad@example.org");
            db.create_message(
                &mid,
                thread2,
                Some("cover-allbad@example.org"),
                "Dev <dev@example.org>",
                &format!("[PATCH {idx}/2] usb: bad {idx}"),
                2000 + i64::from(idx),
                "Commit\n",
                "linux-usb@vger.kernel.org",
                "",
                None,
                None,
            )
            .await?;
            let pid = db.create_patch(ps2, &mid, idx, "diff\n").await?;
            let rev = db
                .create_review(ps2, Some(pid), "mock", "model", None, None)
                .await?;
            db.complete_review(
                rev,
                "Reviewed",
                "done",
                Some("done"),
                None,
                Some("Inline"),
                None,
            )
            .await?;
            db.create_finding(crate::db::Finding {
                review_id: rev,
                severity: Severity::High,
                severity_explanation: None,
                problem: "Bug".to_string(),
                preexisting: Some(false),
                locations: None,
            })
            .await?;
        }
        let ps2_row = PatchsetRow {
            id: ps2,
            message_id: Some("cover-allbad@example.org".to_string()),
            subject: Some("[PATCH 0/2] usb: bad".to_string()),
            total_parts: Some(2),
            received_parts: Some(2),
            ..ps_row
        };
        Reviewer::queue_patchset_notifications(&ctx, &ps2_row).await?;
        let summary_count: i64 = db
            .conn
            .query(
                "SELECT COUNT(*) FROM email_outbox WHERE patchset_id = ? AND kind = 'patchset_summary'",
                libsql::params![ps2],
            )
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert_eq!(
            summary_count, 0,
            "all-issues series must not queue summary email"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_opt_in_patchset_failure_notification_emails() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let policy_path = temp_dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            reply_to = []
            failed_review = "none"

            ["opt-in-author@vger.kernel.org"]
            reply_to = ["author", "list"]
            failed_review = "author"

            ["opt-in-all@vger.kernel.org"]
            reply_to = ["author", "list"]
            cc = ["maint@example.org"]
            failed_review = "all"

            ["opt-out@vger.kernel.org"]
            reply_to = ["author", "list"]
            "#,
        )?;

        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(465),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        let make_ps = |id: i64, mid: &str, subj: &str, mr_url: Option<&str>| PatchsetRow {
            id,
            subject: Some(subj.to_string()),
            status: Some("Failed To Apply".to_string()),
            thread_id: None,
            author: Some("Dev <dev@example.org>".to_string()),
            date: Some(1000),
            message_id: Some(mid.to_string()),
            total_parts: Some(3),
            received_parts: Some(3),
            mailing_lists: vec![],
            subsystems: vec![],
            findings_low: None,
            findings_medium: None,
            findings_high: None,
            findings_critical: None,
            baseline_id: None,
            slug: None,
            failed_reason: None,
            skip_filters: None,
            only_filters: None,
            target_review_count: Some(1),
            model_name: None,
            prompts_git_hash: None,
            baseline_logs: None,
            provider: None,
            embargo_until: None,
            mr_url: mr_url.map(str::to_string),
            mr_title: None,
            mr_number: None,
            priority: None,
        };

        // 1. FailedToApply on opt-in-author list -> 1 PatchsetFailure email to author only.
        let t1 = db
            .create_thread("cover-f1@example.org", "[PATCH 0/3] fail1", 100)
            .await?;
        db.create_message(
            "cover-f1@example.org",
            t1,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/3] fail1",
            100,
            "Cover\n",
            "opt-in-author@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps1 = db
            .create_patchset(
                t1,
                Some("cover-f1@example.org"),
                "cover-f1@example.org",
                "[PATCH 0/3] fail1",
                "Dev <dev@example.org>",
                100,
                3,
                0,
                "opt-in-author@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        let attempts = vec![crate::email_text::ApplyFailureSummary {
            baseline: "bpf-next/master".to_string(),
            outcome: crate::email_text::ApplyAttemptOutcome::PatchFailed {
                part_index: 2,
                total_parts: 3,
                reason: "context does not match",
            },
        }];
        Reviewer::queue_patchset_failure_email(
            &ctx,
            &make_ps(ps1, "cover-f1@example.org", "[PATCH 0/3] fail1", None),
            PatchsetFailureNotice::ApplyFailed {
                total_patches: 3,
                attempts: &attempts,
            },
        )
        .await?;

        let mut rows = db
            .conn
            .query(
                "SELECT status, to_addresses, cc_addresses, in_reply_to, body
                   FROM email_outbox
                  WHERE patchset_id = ? AND kind = 'patchset_failure'",
                libsql::params![ps1],
            )
            .await?;
        let row = rows.next().await?.expect("apply failure email queued");
        assert_eq!(row.get::<String>(0)?, "Pending");
        assert_eq!(row.get::<String>(1)?, "[\"Dev <dev@example.org>\"]");
        assert_eq!(row.get::<String>(2)?, "[]");
        assert_eq!(row.get::<String>(3)?, "cover-f1@example.org");
        let body: String = row.get(4)?;
        assert!(
            body.contains("bpf-next/master: patch 2/3 failed to apply (context does not match)"),
            "{body}"
        );

        // 2. FailedToApply on opt-out list -> 0 emails.
        let t2 = db
            .create_thread("cover-f2@example.org", "[PATCH 0/3] fail2", 200)
            .await?;
        db.create_message(
            "cover-f2@example.org",
            t2,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/3] fail2",
            200,
            "Cover\n",
            "opt-out@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps2 = db
            .create_patchset(
                t2,
                Some("cover-f2@example.org"),
                "cover-f2@example.org",
                "[PATCH 0/3] fail2",
                "Dev <dev@example.org>",
                200,
                3,
                0,
                "opt-out@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        Reviewer::queue_patchset_failure_email(
            &ctx,
            &make_ps(ps2, "cover-f2@example.org", "[PATCH 0/3] fail2", None),
            PatchsetFailureNotice::ApplyFailed {
                total_patches: 3,
                attempts: &attempts,
            },
        )
        .await?;
        let count2: i64 = db
            .conn
            .query(
                "SELECT COUNT(*) FROM email_outbox WHERE patchset_id = ?",
                libsql::params![ps2],
            )
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert_eq!(count2, 0, "opt-out list must not receive failure email");

        // 3. ReviewFailed on opt-in-all list -> 1 PatchsetFailure email to author + list + cc.
        let t3 = db
            .create_thread("cover-f3@example.org", "[PATCH 0/4] fail3", 300)
            .await?;
        db.create_message(
            "cover-f3@example.org",
            t3,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/4] fail3",
            300,
            "Cover\n",
            "opt-in-all@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps3 = db
            .create_patchset(
                t3,
                Some("cover-f3@example.org"),
                "cover-f3@example.org",
                "[PATCH 0/4] fail3",
                "Dev <dev@example.org>",
                300,
                4,
                0,
                "opt-in-all@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        Reviewer::queue_patchset_failure_email(
            &ctx,
            &make_ps(ps3, "cover-f3@example.org", "[PATCH 0/4] fail3", None),
            PatchsetFailureNotice::ReviewFailed {
                total_patches: 4,
                failed_patch_indices: &[2, 4],
            },
        )
        .await?;
        let mut rows3 = db
            .conn
            .query(
                "SELECT to_addresses, cc_addresses, body FROM email_outbox WHERE patchset_id = ? AND kind = 'patchset_failure'",
                libsql::params![ps3],
            )
            .await?;
        let row3 = rows3.next().await?.expect("review failure email queued");
        let to3: Vec<String> = serde_json::from_str(&row3.get::<String>(0)?)?;
        let cc3: Vec<String> = serde_json::from_str(&row3.get::<String>(1)?)?;
        let body3: String = row3.get(2)?;
        assert!(to3.contains(&"Dev <dev@example.org>".to_string()));
        assert!(to3.contains(&"opt-in-all@vger.kernel.org".to_string()));
        assert_eq!(cc3, vec!["maint@example.org".to_string()]);
        assert!(
            body3.contains("Patches that could not be reviewed: 2 and 4."),
            "{body3}"
        );

        // 4. Forge PR never queues mailing-list failure email.
        Reviewer::queue_patchset_failure_email(
            &ctx,
            &make_ps(
                ps2,
                "cover-f2@example.org",
                "[PATCH 0/3] pr",
                Some("https://github.com/org/repo/pull/1"),
            ),
            PatchsetFailureNotice::ReviewFailed {
                total_patches: 3,
                failed_patch_indices: &[1],
            },
        )
        .await?;
        let count_pr: i64 = db
            .conn
            .query(
                "SELECT COUNT(*) FROM email_outbox WHERE patchset_id = ?",
                libsql::params![ps2],
            )
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert_eq!(count_pr, 0);

        Ok(())
    }

    #[tokio::test]
    async fn test_summary_email_skips_placeholder_cover_and_preserves_dry_run_related_notes()
    -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let policy_path = temp_dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            reply_to = []
            positive_review = "none"

            ["linux-usb@vger.kernel.org"]
            reply_to = ["author", "list"]
            positive_review = "all"
            "#,
        )?;

        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        // Dry-run releases unstamped preexisting_disclosures after queueing the per-patch email.
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(465),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: true,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        // Placeholder root message created by ensure_thread_for_message.
        let thread_id = db
            .ensure_thread_for_message("missing-root@example.org", 1000)
            .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                Some("missing-root@example.org"),
                "missing-root@example.org",
                "[PATCH 1/3] usb: clean part",
                "Dev <dev@example.org>",
                1000,
                3,
                0,
                "linux-usb@vger.kernel.org",
                "",
                None,
                1,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.update_patchset_status(ps_id, "Reviewed").await?;

        db.create_message(
            "p1-ph@example.org",
            thread_id,
            Some("missing-root@example.org"),
            "Dev <dev@example.org>",
            "[PATCH 1/3] usb: clean part",
            1001,
            "Clean patch\n\nSigned-off-by: Dev <dev@example.org>\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let p1 = db
            .create_patch(ps_id, "p1-ph@example.org", 1, "diff\n")
            .await?;
        let r1 = db
            .create_review(ps_id, Some(p1), "mock", "model", None, None)
            .await?;
        db.complete_review(r1, "Reviewed", "ok", Some("ok"), None, Some("Clean"), None)
            .await?;

        db.create_message(
            "p2-ph@example.org",
            thread_id,
            Some("missing-root@example.org"),
            "Dev <dev@example.org>",
            "[PATCH 2/3] usb: related bug part",
            1002,
            "Patch 2\n\nSigned-off-by: Dev <dev@example.org>\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let p2 = db
            .create_patch(ps_id, "p2-ph@example.org", 2, "diff\n")
            .await?;
        let r2 = db
            .create_review(ps_id, Some(p2), "mock", "model", None, None)
            .await?;
        db.complete_review(r2, "Reviewed", "ok", Some("ok"), None, Some("Inline"), None)
            .await?;

        // Reserve a related pre-existing bug on patch 2.
        db.reserve_preexisting_disclosures(
            "p2-ph@example.org",
            &[crate::db::NewPreexistingDisclosure {
                fingerprint: "fp-usb-leak".to_string(),
                problem: "usb: pre-existing leak in same function".to_string(),
                severity: Severity::High,
                relation: crate::db::DisclosureRelation::SameCode,
                locations_json: "[]".to_string(),
                bug_key_json: "{}".to_string(),
                report_text: "> err = usb_alloc();\n\nPre-existing leak.".to_string(),
                files: vec!["drivers/usb/core.c".to_string()],
                bug_id: None,
                bugid: None,
            }],
            |_, _| false,
        )
        .await?;

        db.create_message(
            "p3-ph@example.org",
            thread_id,
            Some("missing-root@example.org"),
            "Dev <dev@example.org>",
            "[PATCH 3/3] usb: mixed findings part",
            1003,
            "Patch 3\n\nSigned-off-by: Dev <dev@example.org>\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let p3 = db
            .create_patch(ps_id, "p3-ph@example.org", 3, "diff\n")
            .await?;
        let r3 = db
            .create_review(ps_id, Some(p3), "mock", "model", None, None)
            .await?;
        db.complete_review(r3, "Reviewed", "ok", Some("ok"), None, Some("Inline"), None)
            .await?;
        db.create_finding(Finding {
            review_id: r3,
            severity: Severity::High,
            severity_explanation: None,
            problem: "usb: null deref on error path".to_string(),
            preexisting: Some(false),
            locations: None,
        })
        .await?;
        db.reserve_preexisting_disclosures(
            "p3-ph@example.org",
            &[crate::db::NewPreexistingDisclosure {
                fingerprint: "fp-usb-uaf".to_string(),
                problem: "usb: pre-existing uaf in caller".to_string(),
                severity: Severity::High,
                relation: crate::db::DisclosureRelation::SameCode,
                locations_json: "[]".to_string(),
                bug_key_json: "{}".to_string(),
                report_text: "> kfree(dev);\n\nPre-existing UAF.".to_string(),
                files: vec!["drivers/usb/core.c".to_string()],
                bug_id: None,
                bugid: None,
            }],
            |_, _| false,
        )
        .await?;

        let ps_row = PatchsetRow {
            id: ps_id,
            subject: Some("[PATCH 1/3] usb: clean part".to_string()),
            status: Some("Reviewed".to_string()),
            thread_id: Some(thread_id),
            author: Some("Dev <dev@example.org>".to_string()),
            date: Some(1000),
            message_id: Some("missing-root@example.org".to_string()),
            total_parts: Some(3),
            received_parts: Some(3),
            mailing_lists: vec![],
            subsystems: vec![],
            findings_low: None,
            findings_medium: None,
            findings_high: None,
            findings_critical: None,
            baseline_id: None,
            slug: None,
            failed_reason: None,
            skip_filters: None,
            only_filters: None,
            target_review_count: Some(1),
            model_name: None,
            prompts_git_hash: None,
            baseline_logs: None,
            provider: None,
            embargo_until: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            priority: None,
        };

        Reviewer::queue_patchset_notifications(&ctx, &ps_row).await?;

        let mut rows = db
            .conn
            .query(
                "SELECT status, in_reply_to, subject, to_addresses, body
                   FROM email_outbox
                  WHERE patchset_id = ? AND kind = 'patchset_summary'",
                libsql::params![ps_id],
            )
            .await?;
        let row = rows.next().await?.expect("summary email queued");
        assert_eq!(row.get::<String>(0)?, "Dry-Run");
        assert_eq!(
            row.get::<String>(1)?,
            "p1-ph@example.org",
            "placeholder cover must fall back to patch 1"
        );
        assert_eq!(row.get::<String>(2)?, "Re: [PATCH 1/3] usb: clean part");
        assert!(row.get::<String>(3)?.contains("dev@example.org"));
        let body: String = row.get(4)?;
        let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(body.contains("- Patch 1: no issues found."), "{body}");
        assert!(
            flat.contains("Patch 2 (\"usb: related bug part\"): 1 related pre-existing bug noted"),
            "{body}"
        );
        assert!(
            flat.contains(
                "Patch 3 (\"usb: mixed findings part\"): 1 potential issue (1 High) and 1 related pre-existing bug"
            ),
            "{body}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_dry_run_related_bugs_preserved_on_retry_and_elapsed_embargo() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let policy_path = dir.path().join("email_policy.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            reply_to = []
            positive_review = "none"

            ["linux-usb@vger.kernel.org"]
            reply_to = ["author", "list"]
            positive_review = "all"
            "#,
        )?;

        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(465),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: true,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };

        // Scenario A: Partial-series retry in Dry-Run mode.
        let thread_id = db
            .create_thread("cover-retry@example.org", "usb", 1000)
            .await?;
        db.create_message(
            "cover-retry@example.org",
            thread_id,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/3] usb: retry series",
            1000,
            "Cover\n\nSigned-off-by: Dev <dev@example.org>\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps_id = db
            .create_patchset(
                thread_id,
                Some("cover-retry@example.org"),
                "cover-retry@example.org",
                "[PATCH 0/3] usb: retry series",
                "Dev <dev@example.org>",
                1000,
                3,
                0,
                "linux-usb@vger.kernel.org",
                "",
                None,
                0,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        let baseline_id = db.create_baseline(None, None, None).await?;

        let mut patch_ids = Vec::new();
        for (idx, (msg_id, subj)) in [
            ("p1-retry@example.org", "[PATCH 1/3] usb: clean part"),
            ("p2-retry@example.org", "[PATCH 2/3] usb: related only"),
            ("p3-retry@example.org", "[PATCH 3/3] usb: mixed findings"),
        ]
        .into_iter()
        .enumerate()
        {
            let part_index = (idx + 1) as i64;
            db.create_message(
                msg_id,
                thread_id,
                Some("cover-retry@example.org"),
                "Dev <dev@example.org>",
                subj,
                1000 + part_index,
                "Patch body\n\nSigned-off-by: Dev <dev@example.org>\n",
                "linux-usb@vger.kernel.org",
                "",
                None,
                None,
            )
            .await?;
            let pid = db
                .create_patch(ps_id, msg_id, part_index as u32, "diff\n")
                .await?;
            let rid = db
                .create_review(ps_id, Some(pid), "mock", "model", Some(baseline_id), None)
                .await?;
            db.complete_review(
                rid,
                "Reviewed",
                "ok",
                Some("ok"),
                None,
                Some("Inline"),
                None,
            )
            .await?;
            if part_index == 3 {
                db.create_finding(Finding {
                    review_id: rid,
                    severity: Severity::High,
                    severity_explanation: None,
                    problem: "usb: null deref".to_string(),
                    preexisting: Some(false),
                    locations: None,
                })
                .await?;
            }
            if part_index >= 2 {
                db.reserve_preexisting_disclosures(
                    msg_id,
                    &[crate::db::NewPreexistingDisclosure {
                        fingerprint: format!("fp-retry-{part_index}"),
                        problem: format!("usb: pre-existing bug {part_index}"),
                        severity: Severity::High,
                        relation: crate::db::DisclosureRelation::SameCode,
                        locations_json: "[]".to_string(),
                        bug_key_json: "{}".to_string(),
                        report_text: format!("> bug_{part_index}();\n\nPre-existing bug."),
                        files: vec!["drivers/usb/core.c".to_string()],
                        bug_id: None,
                        bugid: None,
                    }],
                    |_, _| false,
                )
                .await?;
            }
            patch_ids.push((pid, rid, msg_id));
        }

        let input_payload = serde_json::json!({
            "message_id": "cover-retry@example.org",
            "patches": [
                { "index": 1, "message_id": "p1-retry@example.org" },
                { "index": 2, "message_id": "p2-retry@example.org" },
                { "index": 3, "message_id": "p3-retry@example.org" },
            ]
        });

        // Attempt 1 finishes patches 2 and 3 and queues their Dry-Run emails,
        // releasing their unstamped preexisting_disclosures rows.
        for (idx, (pid, rid, msg_id)) in patch_ids.iter().enumerate().skip(1) {
            let findings = if idx == 2 {
                vec![serde_json::json!({
                    "severity": "High",
                    "problem": "usb: null deref",
                    "preexisting": false,
                })]
            } else {
                Vec::new()
            };
            Reviewer::queue_notifications_for_patch(
                &ctx,
                ps_id,
                Some(*rid),
                *pid,
                msg_id,
                "cover-retry@example.org",
                (idx + 1) as i64,
                "Inline",
                Some(&findings),
                "ok",
                true,
            )
            .await?;
            assert!(
                db.preexisting_disclosures_for_patch(msg_id)
                    .await?
                    .is_empty(),
                "Dry-Run releases unstamped reservations on attempt 1"
            );
        }

        // Attempt 2 retries the series: patches 2 and 3 hit the
        // successful_count >= target_review_count path and must NOT overwrite
        // their Dry-Run outbox rows or drop their related pre-existing counts.
        for (idx, (pid, _, _)) in patch_ids.iter().enumerate() {
            let res = Reviewer::process_patch_review(
                &ctx,
                ps_id,
                *pid,
                (idx + 1) as i64,
                "HEAD",
                Some(baseline_id),
                &input_payload,
                None,
                None,
                None,
                "diff\n",
                None,
            )
            .await?;
            assert!(matches!(res, PatchResult::Success));
        }

        // Verify patch 2 was NOT overwritten to Skipped and patch 3 kept its related section.
        for (pid, expected_text) in [
            (patch_ids[1].0, "usb: pre-existing bug 2"),
            (patch_ids[2].0, "usb: pre-existing bug 3"),
        ] {
            let mut rows = db
                .conn
                .query(
                    "SELECT status, body, related_preexisting_count
                       FROM email_outbox
                      WHERE patch_id = ?
                      ORDER BY id DESC LIMIT 1",
                    libsql::params![pid],
                )
                .await?;
            let row = rows.next().await?.expect("patch email outbox row");
            assert_eq!(row.get::<String>(0)?, "Dry-Run");
            let body: String = row.get(1)?;
            assert!(body.contains(expected_text), "{body}");
            assert_eq!(row.get::<i64>(2)?, 1);
        }

        db.update_patchset_status(ps_id, "Reviewed").await?;
        let ps_row = PatchsetRow {
            id: ps_id,
            subject: Some("[PATCH 0/3] usb: retry series".to_string()),
            status: Some("Reviewed".to_string()),
            thread_id: Some(thread_id),
            author: Some("Dev <dev@example.org>".to_string()),
            date: Some(1000),
            message_id: Some("cover-retry@example.org".to_string()),
            total_parts: Some(3),
            received_parts: Some(3),
            mailing_lists: vec![],
            subsystems: vec![],
            findings_low: None,
            findings_medium: None,
            findings_high: None,
            findings_critical: None,
            baseline_id: Some(baseline_id),
            slug: None,
            failed_reason: None,
            skip_filters: None,
            only_filters: None,
            target_review_count: Some(1),
            model_name: None,
            prompts_git_hash: None,
            baseline_logs: None,
            provider: None,
            embargo_until: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            priority: None,
        };
        Reviewer::queue_patchset_summary_email(&ctx, &ps_row).await?;

        let mut rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patchset_id = ? AND kind = 'patchset_summary'",
                libsql::params![ps_id],
            )
            .await?;
        let summary_body: String = rows.next().await?.expect("summary row").get(0)?;
        let flat = summary_body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            summary_body.contains("- Patch 1: no issues found."),
            "{summary_body}"
        );
        assert!(
            flat.contains("Patch 2 (\"usb: related only\"): 1 related pre-existing bug noted"),
            "{summary_body}"
        );
        assert!(
            flat.contains(
                "Patch 3 (\"usb: mixed findings\"): 1 potential issue (1 High) and 1 related pre-existing bug"
            ),
            "{summary_body}"
        );

        // Scenario B: Elapsed embargo (embargo_until <= now) in Dry-Run mode.
        let tid_emb = db
            .create_thread("cover-emb@example.org", "usb", 2000)
            .await?;
        db.create_message(
            "cover-emb@example.org",
            tid_emb,
            None,
            "Dev <dev@example.org>",
            "[PATCH 0/2] usb: elapsed embargo series",
            2000,
            "Cover\n\nSigned-off-by: Dev <dev@example.org>\n",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps_emb = db
            .create_patchset(
                tid_emb,
                Some("cover-emb@example.org"),
                "cover-emb@example.org",
                "[PATCH 0/2] usb: elapsed embargo series",
                "Dev <dev@example.org>",
                2000,
                2,
                0,
                "linux-usb@vger.kernel.org",
                "",
                None,
                0,
                None,
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        // Set an embargo timestamp that has already elapsed in the past.
        db.set_patchset_embargo_until(ps_emb, 1).await?;
        let mut emb_patches = Vec::new();
        for (idx, (msg_id, subj)) in [
            ("p1-emb@example.org", "[PATCH 1/2] usb: emb clean"),
            ("p2-emb@example.org", "[PATCH 2/2] usb: emb related"),
        ]
        .into_iter()
        .enumerate()
        {
            let part_index = (idx + 1) as i64;
            db.create_message(
                msg_id,
                tid_emb,
                Some("cover-emb@example.org"),
                "Dev <dev@example.org>",
                subj,
                2000 + part_index,
                "Patch body\n\nSigned-off-by: Dev <dev@example.org>\n",
                "linux-usb@vger.kernel.org",
                "",
                None,
                None,
            )
            .await?;
            let pid = db
                .create_patch(ps_emb, msg_id, part_index as u32, "diff\n")
                .await?;
            let rid = db
                .create_review(ps_emb, Some(pid), "mock", "model", Some(baseline_id), None)
                .await?;
            db.complete_review(
                rid,
                "Reviewed",
                "ok",
                Some("ok"),
                None,
                Some("Inline"),
                None,
            )
            .await?;
            if part_index == 2 {
                db.reserve_preexisting_disclosures(
                    msg_id,
                    &[crate::db::NewPreexistingDisclosure {
                        fingerprint: "fp-emb-2".to_string(),
                        problem: "usb: embargoed related bug".to_string(),
                        severity: Severity::High,
                        relation: crate::db::DisclosureRelation::SameCode,
                        locations_json: "[]".to_string(),
                        bug_key_json: "{}".to_string(),
                        report_text: "> emb_bug();\n\nPre-existing bug.".to_string(),
                        files: vec!["drivers/usb/core.c".to_string()],
                        bug_id: None,
                        bugid: None,
                    }],
                    |_, _| false,
                )
                .await?;
            }
            emb_patches.push(pid);
        }

        let emb_payload = serde_json::json!({
            "message_id": "cover-emb@example.org",
            "patches": [
                { "index": 1, "message_id": "p1-emb@example.org" },
                { "index": 2, "message_id": "p2-emb@example.org" },
            ]
        });

        // Even though embargo_until == 1 is already <= now, process_patch_review
        // must defer queueing to release_patchset_results so notifications only
        // run once.
        for (idx, pid) in emb_patches.iter().enumerate() {
            let res = Reviewer::process_patch_review(
                &ctx,
                ps_emb,
                *pid,
                (idx + 1) as i64,
                "HEAD",
                Some(baseline_id),
                &emb_payload,
                None,
                None,
                None,
                "diff\n",
                Some(1),
            )
            .await?;
            assert!(matches!(res, PatchResult::Success));
        }
        assert!(
            !db.has_active_email_outbox_for_patch(emb_patches[1]).await?,
            "elapsed embargo must defer per-patch queueing until release"
        );
        assert_eq!(
            db.preexisting_disclosures_for_patch("p2-emb@example.org")
                .await?
                .len(),
            1,
            "reservations must remain intact until release_patchset_results"
        );

        db.update_patchset_status(ps_emb, "Reviewed").await?;
        let emb_ps_row = PatchsetRow {
            id: ps_emb,
            subject: Some("[PATCH 0/2] usb: elapsed embargo series".to_string()),
            message_id: Some("cover-emb@example.org".to_string()),
            thread_id: Some(tid_emb),
            total_parts: Some(2),
            received_parts: Some(2),
            embargo_until: Some(1),
            ..ps_row
        };
        Reviewer::release_patchset_results(&ctx, &emb_ps_row).await?;

        let mut p2_rows = db
            .conn
            .query(
                "SELECT status, body, related_preexisting_count
                   FROM email_outbox
                  WHERE patch_id = ?
                  ORDER BY id DESC LIMIT 1",
                libsql::params![emb_patches[1]],
            )
            .await?;
        let p2_row = p2_rows.next().await?.expect("patch 2 outbox row");
        assert_eq!(p2_row.get::<String>(0)?, "Dry-Run");
        assert!(
            p2_row
                .get::<String>(1)?
                .contains("usb: embargoed related bug")
        );
        assert_eq!(p2_row.get::<i64>(2)?, 1);

        let mut emb_sum_rows = db
            .conn
            .query(
                "SELECT body FROM email_outbox WHERE patchset_id = ? AND kind = 'patchset_summary'",
                libsql::params![ps_emb],
            )
            .await?;
        let emb_sum_body: String = emb_sum_rows
            .next()
            .await?
            .expect("emb summary row")
            .get(0)?;
        let emb_flat = emb_sum_body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            emb_sum_body.contains("- Patch 1: no issues found."),
            "{emb_sum_body}"
        );
        assert!(
            emb_flat.contains("Patch 2 (\"usb: emb related\"): 1 related pre-existing bug noted"),
            "{emb_sum_body}"
        );
        Ok(())
    }

    #[test]
    fn test_configure_worker_command_forwards_docs_flags_and_settings_path() {
        let mut settings = Settings::new().unwrap();
        settings.review.cli_docs = vec![
            "/srv/specs/hw.json".to_string(),
            "/srv/specs/threat-model.md".to_string(),
        ];

        let args_of = |cmd: &Command| -> Vec<String> {
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let env_of = |cmd: &Command, key: &str| -> Option<String> {
            cmd.as_std()
                .get_envs()
                .find(|(k, _)| *k == key)
                .and_then(|(_, v)| v.map(|val| val.to_string_lossy().into_owned()))
        };

        // 1. ignore_file_docs takes precedence over trust_daemon_file_docs and forwards repeatable --docs.
        let mut cmd_ignore = Command::new("sashiko");
        configure_worker_command(
            &mut cmd_ignore,
            &settings,
            "HEAD",
            Some(1),
            None,
            None,
            &WorkerSubprocessOverrides {
                settings_path: Some(PathBuf::from("/etc/sashiko/daemon.toml")),
                ignore_file_docs: true,
                trust_daemon_file_docs: true,
                ..Default::default()
            },
        );
        let args = args_of(&cmd_ignore);
        assert!(args.iter().any(|a| a == "--ignore-file-docs"));
        assert!(!args.iter().any(|a| a == "--trust-daemon-file-docs"));
        let forwarded_docs: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "--docs")
            .map(|w| w[1].as_str())
            .collect();
        assert_eq!(
            forwarded_docs,
            vec!["/srv/specs/hw.json", "/srv/specs/threat-model.md"]
        );
        assert_eq!(
            env_of(&cmd_ignore, "SASHIKO_CONFIG").as_deref(),
            Some("/etc/sashiko/daemon.toml")
        );

        // 2. trust_daemon_file_docs forwards --trust-daemon-file-docs when ignore_file_docs is false.
        let mut cmd_trust = Command::new("sashiko");
        configure_worker_command(
            &mut cmd_trust,
            &settings,
            "HEAD",
            None,
            None,
            None,
            &WorkerSubprocessOverrides {
                settings_path: Some(PathBuf::from("/xdg/sashiko.toml")),
                ignore_file_docs: false,
                trust_daemon_file_docs: true,
                ..Default::default()
            },
        );
        let trust_args = args_of(&cmd_trust);
        assert!(trust_args.iter().any(|a| a == "--trust-daemon-file-docs"));
        assert!(!trust_args.iter().any(|a| a == "--ignore-file-docs"));
        assert_eq!(
            env_of(&cmd_trust, "SASHIKO_CONFIG").as_deref(),
            Some("/xdg/sashiko.toml")
        );

        // 3. Default overrides emit neither doc-trust flag and no --docs when cli_docs is empty.
        let default_settings = Settings::new().unwrap();
        let mut cmd_default = Command::new("sashiko");
        configure_worker_command(
            &mut cmd_default,
            &default_settings,
            "HEAD",
            None,
            None,
            None,
            &WorkerSubprocessOverrides::default(),
        );
        let default_args = args_of(&cmd_default);
        assert!(!default_args.iter().any(|a| a == "--ignore-file-docs"));
        assert!(!default_args.iter().any(|a| a == "--trust-daemon-file-docs"));
        assert!(!default_args.iter().any(|a| a == "--docs"));
    }

    #[test]
    fn test_extract_new_tool_output_updates_ignores_prior_turns() {
        use crate::ai::{AiMessage, AiRole, ToolCall};

        let make_assistant = |calls: Vec<(&str, &str, Value)>| AiMessage {
            role: AiRole::Assistant,
            content: None,
            thought: None,
            thought_signature: None,
            tool_calls: Some(
                calls
                    .into_iter()
                    .map(|(id, name, args)| ToolCall {
                        id: id.to_string(),
                        function_name: name.to_string(),
                        arguments: args,
                        thought_signature: None,
                    })
                    .collect(),
            ),
            tool_call_id: None,
        };
        let make_tool = |id: &str, body: &str| AiMessage {
            role: AiRole::Tool,
            content: Some(body.to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: Some(id.to_string()),
        };
        let user_msg = |text: &str| AiMessage {
            role: AiRole::User,
            content: Some(text.to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        };

        // Turn 1: initial user prompt has no tool outputs.
        let mut history = vec![user_msg("review patch")];
        assert!(extract_new_tool_output_updates(&history).is_empty());

        // Turn 2: trailing tool response from turn 1 is emitted once.
        history.push(make_assistant(vec![(
            "c1",
            "git_grep",
            serde_json::json!({"pattern": "foo"}),
        )]));
        history.push(make_tool("c1", "old-output"));
        let turn2 = extract_new_tool_output_updates(&history);
        assert_eq!(turn2.len(), 1);
        assert_eq!(turn2[0].0, "git_grep");
        assert_eq!(turn2[0].2, "old-output".len());

        // Turn 3: prior turn's c1 must not be re-emitted; only c2 and c3 are emitted.
        history.push(make_assistant(vec![
            ("c2", "git_show", serde_json::json!({"object": "HEAD"})),
            ("c3", "git_read_files", serde_json::json!({"files": []})),
        ]));
        history.push(make_tool("c2", "12345"));
        history.push(make_tool("c3", "1234567"));
        let turn3 = extract_new_tool_output_updates(&history);
        assert_eq!(turn3.len(), 2);
        assert_eq!(turn3[0].0, "git_show");
        assert_eq!(turn3[0].2, 5);
        assert_eq!(turn3[1].0, "git_read_files");
        assert_eq!(turn3[1].2, 7);

        // Penultimate-turn tools followed by a final-turn budget user prompt are still captured.
        history.push(make_assistant(vec![(
            "c4",
            "git_diff",
            serde_json::json!({"target_revision": "HEAD"}),
        )]));
        history.push(make_tool("c4", "final-tool-output"));
        history.push(user_msg("TURN BUDGET EXHAUSTED"));
        let final_turn = extract_new_tool_output_updates(&history);
        assert_eq!(final_turn.len(), 1);
        assert_eq!(final_turn[0].0, "git_diff");
        assert_eq!(final_turn[0].2, "final-tool-output".len());

        // Nudge / validation feedback after tools yields zero updates.
        history.push(make_assistant(vec![]));
        history.push(user_msg("format error, retry"));
        assert!(extract_new_tool_output_updates(&history).is_empty());
    }

    #[tokio::test]
    async fn test_respin_pacing_release_clean_suppressed_and_fresh_embargo() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let policy_path = dir.path().join("email_policy.toml");
        std::fs::write(
            &policy_path,
            r#"
            [defaults]
            reply_to = []
            positive_review = "none"

            ["linux-usb@vger.kernel.org"]
            reply_to = ["author", "list"]
            positive_review = "all"
            "#,
        )?;

        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.review.email_policy_path = policy_path.to_str().unwrap().to_string();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(465),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: true,
        });

        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;
        let baseline_id = db.create_baseline(None, Some("main"), Some("HEAD")).await?;
        let ctx = ReviewContext {
            review_tasks: TaskTracker::new(),
            semaphore: Arc::new(Semaphore::new(1)),
            llm_semaphore: Arc::new(Semaphore::new(1)),
            db: db.clone(),
            settings: settings.clone(),
            baseline_registry: Arc::new(BaselineRegistry::new(Path::new("."), None, None)?),
            quota_manager: Arc::new(QuotaManager::new()),
            target_review_count: 1,
            provider: Arc::new(MockProvider),
            worker_overrides: WorkerSubprocessOverrides::default(),
            shutdown: WorkerShutdown::default(),
        };
        let now = chrono::Utc::now().timestamp();

        let make_row =
            |id: i64, tid: i64, msg_id: &str, subj: &str, embargo: Option<i64>| PatchsetRow {
                id,
                subject: Some(subj.to_string()),
                status: Some("Reviewed".to_string()),
                thread_id: Some(tid),
                author: Some("Dev <dev@example.org>".to_string()),
                date: Some(now - 600),
                message_id: Some(msg_id.to_string()),
                total_parts: Some(1),
                received_parts: Some(1),
                mailing_lists: vec![],
                subsystems: vec![],
                findings_low: None,
                findings_medium: None,
                findings_high: None,
                findings_critical: None,
                baseline_id: Some(baseline_id),
                slug: None,
                failed_reason: None,
                skip_filters: None,
                only_filters: None,
                target_review_count: Some(1),
                model_name: None,
                prompts_git_hash: None,
                baseline_logs: None,
                provider: None,
                embargo_until: embargo,
                mr_url: None,
                mr_title: None,
                mr_number: None,
                priority: None,
            };

        // 1. Clean paced v2 releases immediately even with embargo_until in the future.
        let t_clean = db
            .create_thread("clean-v2@example.org", "[PATCH v2] usb: clean", now)
            .await?;
        db.create_message(
            "clean-v2@example.org",
            t_clean,
            None,
            "Dev <dev@example.org>",
            "[PATCH v2] usb: clean",
            now,
            "body",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps_clean = db
            .create_patchset(
                t_clean,
                Some("clean-v2@example.org"),
                "clean-v2@example.org",
                "[PATCH v2] usb: clean",
                "Dev <dev@example.org>",
                now,
                1,
                3,
                "linux-usb@vger.kernel.org",
                "",
                Some(2),
                1,
                None,
                true,
                None,
                None,
            )
            .await?
            .unwrap();
        let p_clean = db
            .create_patch(ps_clean, "clean-v2@example.org", 1, "diff\n")
            .await?;
        let r_clean = db
            .create_review(
                ps_clean,
                Some(p_clean),
                "mock",
                "model",
                Some(baseline_id),
                None,
            )
            .await?;
        db.complete_review(
            r_clean,
            "Reviewed",
            "ok",
            Some("ok"),
            None,
            Some("No issues."),
            None,
        )
        .await?;
        db.set_patchset_embargo_until(ps_clean, now + 86_400)
            .await?;
        db.complete_patchset_review_status(ps_clean, "Reviewed")
            .await?;

        // Stale cached embargo_until = None must refresh from DB and defer per-patch queueing.
        let payload = serde_json::json!({
            "message_id": "clean-v2@example.org",
            "patches": [{ "index": 1, "message_id": "clean-v2@example.org" }]
        });
        let res = Reviewer::process_patch_review(
            &ctx,
            ps_clean,
            p_clean,
            1,
            "HEAD",
            Some(baseline_id),
            &payload,
            None,
            None,
            None,
            "diff\n",
            None,
        )
        .await?;
        assert!(matches!(res, PatchResult::Success));
        assert!(
            !db.has_active_email_outbox_for_patch(p_clean).await?,
            "stale None embargo_until must re-read DB and defer queueing"
        );

        let clean_row = make_row(
            ps_clean,
            t_clean,
            "clean-v2@example.org",
            "[PATCH v2] usb: clean",
            Some(now + 86_400),
        );
        Reviewer::release_patchset_results(&ctx, &clean_row).await?;
        assert_eq!(db.get_patchset_embargo_until(ps_clean).await?, None);
        assert!(db.has_active_email_outbox_for_patch(p_clean).await?);

        // 2. Suppressed v1 with findings stays embargoed until expiry, then clears without queueing mail.
        let t_sup = db
            .create_thread("sup-rel@example.org", "[PATCH] usb: buggy", now - 600)
            .await?;
        db.create_message(
            "sup-rel@example.org",
            t_sup,
            None,
            "Dev <dev@example.org>",
            "[PATCH] usb: buggy",
            now - 600,
            "body",
            "linux-usb@vger.kernel.org",
            "",
            None,
            None,
        )
        .await?;
        let ps_sup = db
            .create_patchset(
                t_sup,
                Some("sup-rel@example.org"),
                "sup-rel@example.org",
                "[PATCH] usb: buggy",
                "Dev <dev@example.org>",
                now - 600,
                1,
                3,
                "linux-usb@vger.kernel.org",
                "",
                Some(1),
                1,
                None,
                true,
                None,
                None,
            )
            .await?
            .unwrap();
        let p_sup = db
            .create_patch(ps_sup, "sup-rel@example.org", 1, "diff\n")
            .await?;
        let r_sup = db
            .create_review(
                ps_sup,
                Some(p_sup),
                "mock",
                "model",
                Some(baseline_id),
                None,
            )
            .await?;
        db.execute(
            "INSERT INTO findings (review_id, severity, severity_explanation, problem, suggestion, preexisting)
             VALUES (?, 2, 'Medium', 'null deref', 'check null', 0)",
            libsql::params![r_sup],
        )
        .await?;
        db.complete_review(
            r_sup,
            "Reviewed",
            "bug",
            Some("bug"),
            None,
            Some("Inline"),
            None,
        )
        .await?;
        db.set_patchset_embargo_until(ps_sup, now + 86_400).await?;
        db.complete_patchset_review_status(ps_sup, "Reviewed")
            .await?;
        assert!(
            db.suppress_superseded_patchset_notifications(ps_sup)
                .await?
        );

        let sup_future_row = make_row(
            ps_sup,
            t_sup,
            "sup-rel@example.org",
            "[PATCH] usb: buggy",
            Some(now + 86_400),
        );
        Reviewer::release_patchset_results(&ctx, &sup_future_row).await?;
        assert_eq!(
            db.get_patchset_embargo_until(ps_sup).await?,
            Some(now + 86_400),
            "suppressed patchset with findings must stay embargoed until expiry"
        );

        db.set_patchset_embargo_until(ps_sup, now - 10).await?;
        let sup_expired_row = make_row(
            ps_sup,
            t_sup,
            "sup-rel@example.org",
            "[PATCH] usb: buggy",
            Some(now - 10),
        );
        Reviewer::release_patchset_results(&ctx, &sup_expired_row).await?;
        assert_eq!(db.get_patchset_embargo_until(ps_sup).await?, None);
        assert!(
            !db.has_active_email_outbox_for_patch(p_sup).await?,
            "suppressed patchset must not queue email on expiry"
        );

        // 3. Stale embargo-release token racing with rerun_patchset must not
        // cancel rerun outbox rows or clear embargo_until.
        db.set_patchset_embargo_until(ps_sup, now - 5).await?;
        assert!(
            db.suppress_superseded_patchset_notifications(ps_sup)
                .await?
        );
        let (_, stale_tok) = db
            .claim_patchset_embargo_release_with_token(ps_sup, now)
            .await?
            .expect("should claim expired suppressed patchset");
        db.rerun_patchset(ps_sup).await?;
        db.execute(
            "INSERT INTO email_outbox (patch_id, status, to_addresses, cc_addresses, subject, in_reply_to, references_hdr, body, created_at)
             VALUES (?, 'Pending', '[]', '[]', 's', 'm', 'm', 'b', ?)",
            libsql::params![p_sup, now],
        )
        .await?;
        Reviewer::clear_suppressed_embargo_with_token(&db, ps_sup, stale_tok).await?;
        assert_eq!(db.get_patchset_embargo_until(ps_sup).await?, Some(now - 5));
        assert!(db.has_active_email_outbox_for_patch(p_sup).await?);

        // 4. Late embargo set before queue_notifications writes to the outbox
        // must skip queueing and preserve unstamped preexisting_disclosures
        // across Send (Pending and Dry-Run), Mute, and bot-loop paths so
        // CLEAN_PATCHSET_PREDICATE does not release a disclosure-only patchset
        // early; once expired, release_patchset_results flushes with a token.
        let mut live_settings = settings.clone();
        live_settings.smtp.as_mut().unwrap().dry_run = false;
        let live_ctx = ReviewContext {
            settings: live_settings,
            ..ctx.clone()
        };
        let seed_embargoed_disclosure = |mid: &'static str,
                                         author: &'static str,
                                         to: &'static str,
                                         fp: &'static str| {
            let db = &db;
            async move {
                let tid = db
                    .create_thread(mid, "[PATCH] usb: disclosure only", now - 300)
                    .await?;
                db.create_message(
                    mid,
                    tid,
                    None,
                    author,
                    "[PATCH] usb: disclosure only",
                    now - 300,
                    "Commit body\n\nSigned-off-by: Dev <dev@example.org>\n",
                    to,
                    "",
                    None,
                    None,
                )
                .await?;
                let ps = db
                    .create_patchset(
                        tid,
                        Some(mid),
                        mid,
                        "[PATCH] usb: disclosure only",
                        author,
                        now - 300,
                        1,
                        3,
                        to,
                        "",
                        Some(1),
                        1,
                        None,
                        true,
                        None,
                        None,
                    )
                    .await?
                    .unwrap();
                let pid = db.create_patch(ps, mid, 1, "diff\n").await?;
                let rid = db
                    .create_review(ps, Some(pid), "mock", "model", Some(baseline_id), None)
                    .await?;
                db.complete_review(
                    rid,
                    "Reviewed",
                    "ok",
                    Some("ok"),
                    None,
                    Some("Inline"),
                    None,
                )
                .await?;
                db.execute(
                    "INSERT INTO preexisting_disclosures
                        (patch_message_id, fingerprint, problem, severity, relation, locations_json, bug_key_json, report_text, reserved_at)
                     VALUES (?1, ?2, 'preexisting bug', 4, 'same_code', '[]', '{}', 'note', ?3)",
                    libsql::params![mid, fp, now],
                )
                .await?;
                db.set_patchset_embargo_until(ps, now + 86_400).await?;
                Ok::<_, anyhow::Error>((tid, ps, pid, rid))
            }
        };
        let count_disc = |mid: &'static str, stamped: bool| {
            let db = &db;
            async move {
                let sql = if stamped {
                    "SELECT COUNT(*) FROM preexisting_disclosures WHERE patch_message_id = ? AND disclosed_at IS NOT NULL"
                } else {
                    "SELECT COUNT(*) FROM preexisting_disclosures WHERE patch_message_id = ? AND disclosed_at IS NULL"
                };
                let mut r = db.conn.query(sql, libsql::params![mid]).await?;
                Ok::<i64, anyhow::Error>(r.next().await?.unwrap().get(0)?)
            }
        };

        let (t_send, ps_send, p_send, r_send) = seed_embargoed_disclosure(
            "emb-race-send@example.org",
            "Dev <dev@example.org>",
            "linux-usb@vger.kernel.org",
            "fp-race-send",
        )
        .await?;
        let (_, ps_dry, p_dry, r_dry) = seed_embargoed_disclosure(
            "emb-race-dry@example.org",
            "Dev <dev@example.org>",
            "linux-usb@vger.kernel.org",
            "fp-race-dry",
        )
        .await?;
        let (t_mute, ps_mute, p_mute, r_mute) = seed_embargoed_disclosure(
            "emb-race-mute@example.org",
            "Dev <dev@example.org>",
            "linux-muted@vger.kernel.org",
            "fp-race-mute",
        )
        .await?;
        let (_, ps_bot, p_bot, r_bot) = seed_embargoed_disclosure(
            "emb-race-bot@example.org",
            "Sashiko <sashiko@sashiko.dev>",
            "linux-usb@vger.kernel.org",
            "fp-race-bot",
        )
        .await?;

        let empty_findings = Vec::new();
        for (c, ps, rid, pid, mid) in [
            (
                &live_ctx,
                ps_send,
                r_send,
                p_send,
                "emb-race-send@example.org",
            ),
            (&ctx, ps_dry, r_dry, p_dry, "emb-race-dry@example.org"),
            (
                &live_ctx,
                ps_mute,
                r_mute,
                p_mute,
                "emb-race-mute@example.org",
            ),
            (&live_ctx, ps_bot, r_bot, p_bot, "emb-race-bot@example.org"),
        ] {
            Reviewer::queue_notifications(
                c,
                ps,
                Some(rid),
                pid,
                mid,
                mid,
                1,
                "Inline",
                Some(&empty_findings),
                "ok",
            )
            .await?;
            assert!(
                !db.has_active_email_outbox_for_patch(pid).await?,
                "{mid} must not queue email while embargoed without token"
            );
            assert_eq!(
                count_disc(mid, false).await?,
                1,
                "{mid} must keep unstamped disclosure while embargoed"
            );
        }

        // Disclosure-only patchset stays embargoed while embargo_until > now,
        // then sends and stamps once expired.
        db.complete_patchset_review_status(ps_send, "Reviewed")
            .await?;
        let send_future = make_row(
            ps_send,
            t_send,
            "emb-race-send@example.org",
            "[PATCH] usb: disclosure only",
            Some(now + 86_400),
        );
        Reviewer::release_patchset_results(&live_ctx, &send_future).await?;
        assert_eq!(
            db.get_patchset_embargo_until(ps_send).await?,
            Some(now + 86_400)
        );
        assert!(!db.has_active_email_outbox_for_patch(p_send).await?);
        assert_eq!(count_disc("emb-race-send@example.org", false).await?, 1);

        db.set_patchset_embargo_until(ps_send, now - 10).await?;
        let send_expired = make_row(
            ps_send,
            t_send,
            "emb-race-send@example.org",
            "[PATCH] usb: disclosure only",
            Some(now - 10),
        );
        Reviewer::release_patchset_results(&live_ctx, &send_expired).await?;
        assert_eq!(db.get_patchset_embargo_until(ps_send).await?, None);
        assert!(db.has_active_email_outbox_for_patch(p_send).await?);
        assert_eq!(count_disc("emb-race-send@example.org", true).await?, 1);

        // Once expired, a muted patchset queues Muted with a token and drops
        // its unstamped disclosure reservation.
        db.complete_patchset_review_status(ps_mute, "Reviewed")
            .await?;
        db.set_patchset_embargo_until(ps_mute, now - 10).await?;
        let mute_expired = make_row(
            ps_mute,
            t_mute,
            "emb-race-mute@example.org",
            "[PATCH] usb: disclosure only",
            Some(now - 10),
        );
        Reviewer::release_patchset_results(&live_ctx, &mute_expired).await?;
        assert_eq!(db.get_patchset_embargo_until(ps_mute).await?, None);
        assert!(db.has_active_email_outbox_for_patch(p_mute).await?);
        assert_eq!(count_disc("emb-race-mute@example.org", false).await?, 0);

        Ok(())
    }

    #[tokio::test]
    async fn test_queue_patchwork_check_honors_smtp_dry_run() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.database.url = ":memory:".to_string();
        settings.smtp = None;
        let db = Arc::new(Database::new(&settings.database).await?);
        db.migrate().await?;

        let (ps_dry, _) = reuse_test_series(&db, "pw-dry", CLEAN_DIFF, CLEAN_PATCH_ID).await?;
        let (ps_live, _) = reuse_test_series(&db, "pw-live", CLEAN_DIFF, CLEAN_PATCH_ID).await?;
        let (ps_none, _) = reuse_test_series(&db, "pw-none", CLEAN_DIFF, CLEAN_PATCH_ID).await?;

        let pw_policy = crate::email_policy::PatchworkPolicy {
            enabled: true,
            api_url: Some("https://patchwork.kernel.org/api/1.3".to_string()),
            ..Default::default()
        };
        let check = crate::patchwork::PatchworkCheckResult::inherited_clean();
        let smtp = |dry_run| crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("127.0.0.1".to_string()),
            port: Some(465),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@example.org".to_string(),
            reply_to: None,
            dry_run,
        };

        let mut dry_settings = settings.clone();
        dry_settings.smtp = Some(smtp(true));
        let dry_ctx = reuse_test_ctx(&dry_settings, &db);
        Reviewer::queue_patchwork_check(
            &dry_ctx,
            ps_dry,
            &pw_policy,
            &check,
            "<pw-dry@example.org>",
            "[PATCH] dry",
            "https://sashiko.dev/#/patchset/pw-dry@example.org?part=1",
        )
        .await?;
        assert!(db.lock_pending_patchwork().await?.is_none());

        let mut live_settings = settings.clone();
        live_settings.smtp = Some(smtp(false));
        let live_ctx = reuse_test_ctx(&live_settings, &db);
        Reviewer::queue_patchwork_check(
            &live_ctx,
            ps_live,
            &pw_policy,
            &check,
            "<pw-live@example.org>",
            "[PATCH] live",
            "https://sashiko.dev/#/patchset/pw-live@example.org?part=1",
        )
        .await?;

        // Omitting [smtp] leaves Patchwork API-only deployments Pending.
        let none_ctx = reuse_test_ctx(&settings, &db);
        Reviewer::queue_patchwork_check(
            &none_ctx,
            ps_none,
            &pw_policy,
            &check,
            "<pw-none@example.org>",
            "[PATCH] none",
            "https://sashiko.dev/#/patchset/pw-none@example.org?part=1",
        )
        .await?;

        let status_of = |msg: &'static str| {
            let db = Arc::clone(&db);
            async move {
                let mut rows = db
                    .read_conn()
                    .query(
                        "SELECT status FROM patchwork_outbox WHERE patch_msg_id = ?",
                        libsql::params![msg],
                    )
                    .await?;
                Ok::<String, anyhow::Error>(rows.next().await?.unwrap().get(0)?)
            }
        };
        assert_eq!(status_of("<pw-dry@example.org>").await?, "Dry-Run");
        assert_eq!(status_of("<pw-live@example.org>").await?, "Pending");
        assert_eq!(status_of("<pw-none@example.org>").await?, "Pending");

        Ok(())
    }
}
