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

use super::{BaselineAttempt, BaselineWorktreeOutcome, GitWorktree, ReviewContext};
use crate::db::{Database, PatchsetRow};
use crate::email_policy::EmailPolicyConfig;
use anyhow::{Result, anyhow};
use serde::Serialize;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::Instant;
use tracing::warn;

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(120);
const PROGRESS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(5);

pub(super) type PatchDiff = (i64, i64, String, String, String, i64, String);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Deadline {
    Running(Instant),
    Paused,
}

/// Cleanup has its own deadline, including cleanup between baseline candidates.
/// A watch channel lets the outer attempt timer suspend without borrowing the
/// preparation state that the attempt itself is updating.
#[derive(Clone)]
struct AttemptBudget(tokio::sync::watch::Sender<Deadline>);

impl AttemptBudget {
    fn new() -> Self {
        Self(tokio::sync::watch::channel(Deadline::Paused).0)
    }

    fn start(&self, duration: Duration) -> Result<()> {
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or_else(|| anyhow!("Preparation timeout is too large"))?;
        self.0.send_replace(Deadline::Running(deadline));
        Ok(())
    }

    fn pause(&self) -> PausedBudget {
        let remaining = match self.0.send_replace(Deadline::Paused) {
            Deadline::Running(deadline) => Some(deadline.saturating_duration_since(Instant::now())),
            Deadline::Paused => None,
        };
        PausedBudget(self.clone(), remaining)
    }

    async fn expired(&self) {
        let mut updates = self.0.subscribe();
        loop {
            let state = *updates.borrow_and_update();
            match state {
                Deadline::Running(deadline) => tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {
                        if *updates.borrow() == state {
                            return;
                        }
                    }
                    _ = updates.changed() => {}
                },
                Deadline::Paused => {
                    let _ = updates.changed().await;
                }
            }
        }
    }
}

struct PausedBudget(AttemptBudget, Option<Duration>);

impl Drop for PausedBudget {
    fn drop(&mut self) {
        if let Some(remaining) = self.1 {
            let deadline = Instant::now()
                .checked_add(remaining)
                .unwrap_or_else(Instant::now);
            self.0.0.send_replace(Deadline::Running(deadline));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    CheckingClaim,
    LoadingInputs,
    SelectingBaselines,
    ResolvingPrerequisites,
    FetchingBaseline,
    ResolvingCommit,
    CheckingBaseline,
    CreatingWorktree,
    ApplyingPrerequisites,
    ApplyingPatches,
    RecordingBaseline,
    CleaningUp,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Self::CheckingClaim => "Checking the review claim",
            Self::LoadingInputs => "Loading preparation inputs",
            Self::SelectingBaselines => "Selecting candidate baselines",
            Self::ResolvingPrerequisites => "Resolving prerequisites",
            Self::FetchingBaseline => "Fetching a baseline",
            Self::ResolvingCommit => "Resolving a baseline commit",
            Self::CheckingBaseline => "Checking a baseline",
            Self::CreatingWorktree => "Creating a worktree",
            Self::ApplyingPrerequisites => "Applying prerequisites",
            Self::ApplyingPatches => "Applying target patches",
            Self::RecordingBaseline => "Recording the selected baseline",
            Self::CleaningUp => "Cleaning up preparation resources",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Running,
    RetryWaiting,
    Ready,
    NoBaseline,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Running => "Preparing",
            Self::RetryWaiting => "Retrying",
            Self::Ready => "Ready",
            Self::NoBaseline => "Failed To Apply",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Serialize)]
struct TimedOutAttempt {
    attempt: u64,
    stage: Stage,
    stage_label: &'static str,
    timed_out_at: i64,
}

#[derive(Serialize)]
struct Progress {
    status: Status,
    stage: Stage,
    stage_label: &'static str,
    attempt: u64,
    total_attempts: u64,
    timeout_seconds: u64,
    attempt_started_at: i64,
    stage_started_at: i64,
    finished_at: Option<i64>,
    retry_at: Option<i64>,
    timed_out_attempts: Vec<TimedOutAttempt>,
}

/// The worktree is owned outside the future bounded by the attempt deadline.
/// A cancelled populate/apply therefore leaves an explicitly removable checkout.
pub(super) struct Preparation {
    pub(super) worktree: Option<GitWorktree>,
    pub(super) attempts: Vec<BaselineAttempt>,
    db: Arc<Database>,
    patchset_id: i64,
    progress: Progress,
    publish: bool,
    cleanup_timeout: Duration,
    budget: AttemptBudget,
    remote_writes: crate::git_ops::PendingWrites,
}

pub(super) async fn persist_progress(db: &Database, id: i64, logs: &str) {
    match tokio::time::timeout(
        PROGRESS_WRITE_TIMEOUT,
        db.update_patchset_preparation_logs(id, logs),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!("Failed to save preparation progress: {error:#}"),
        Err(_) => warn!("Timed out saving preparation progress"),
    }
}

impl Preparation {
    pub(super) fn new(ctx: &ReviewContext, patchset_id: i64) -> Self {
        let now = chrono::Utc::now().timestamp();
        Self {
            worktree: None,
            attempts: Vec::new(),
            db: ctx.db.clone(),
            patchset_id,
            progress: Progress {
                status: Status::Running,
                stage: Stage::LoadingInputs,
                stage_label: Stage::LoadingInputs.label(),
                attempt: 1,
                total_attempts: u64::from(ctx.settings.review.preparation_max_retries) + 1,
                timeout_seconds: ctx.settings.review.preparation_timeout_seconds.get(),
                attempt_started_at: now,
                stage_started_at: now,
                finished_at: None,
                retry_at: None,
                timed_out_attempts: Vec::new(),
            },
            publish: true,
            cleanup_timeout: CLEANUP_TIMEOUT,
            budget: AttemptBudget::new(),
            remote_writes: crate::git_ops::PendingWrites::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn unreported(ctx: &ReviewContext, patchset_id: i64) -> Self {
        let mut preparation = Self::new(ctx, patchset_id);
        preparation.publish = false;
        preparation
    }

    fn set_stage(&mut self, stage: Stage, started_at: i64) {
        self.progress.stage = stage;
        self.progress.stage_label = stage.label();
        self.progress.stage_started_at = started_at;
    }

    pub(super) async fn stage(&mut self, stage: Stage) {
        self.set_stage(stage, chrono::Utc::now().timestamp());
        self.persist().await;
    }

    async fn require_active(&mut self) -> std::result::Result<(), Failure> {
        let patchset_id = self.patchset_id;
        let started_at = chrono::Utc::now().timestamp();
        // Allow for the SQLite busy timeout on each attempt plus retry backoff.
        let check = super::Reviewer::check_patchset_claim_active_with_retry(&self.db, patchset_id);
        match tokio::time::timeout(Duration::from_secs(30), check).await {
            Ok(Ok(true)) => return Ok(()),
            Ok(Ok(false)) => return Err(Failure::Cancelled),
            Ok(Err(error)) => warn!("Claim check failed for patchset {patchset_id}: {error:#}"),
            Err(_) => warn!("Claim check timed out for patchset {patchset_id}"),
        }
        // Successful checks leave the timed-out stage visible during backoff.
        self.set_stage(Stage::CheckingClaim, started_at);
        Err(Failure::Operation(Stage::CheckingClaim))
    }

    pub(super) fn worktree(&self) -> Result<&GitWorktree> {
        self.worktree
            .as_ref()
            .ok_or_else(|| anyhow!("Preparation worktree is missing"))
    }

    pub(super) fn logs(&self) -> String {
        self.log_entries(&self.attempts)
    }

    fn log_entries(&self, attempts: &[BaselineAttempt]) -> String {
        // Legacy baseline attempt entries retain their shape and position.
        let mut entries: Vec<_> = attempts
            .iter()
            .map(|attempt| serde_json::json!(attempt))
            .collect();
        if self.publish {
            entries.push(serde_json::json!({
                "baseline": "Preparation",
                "status": self.progress.status.label(),
                "log": format!("{}; attempt {} of {}.", self.progress.stage.label(),
                    self.progress.attempt, self.progress.total_attempts),
                "preparation": self.progress,
            }));
        }
        serde_json::Value::Array(entries).to_string()
    }

    async fn persist(&self) {
        if self.publish {
            // Polls only consume the preparation entry. Serializing every
            // previous baseline here would make a long search quadratic.
            persist_progress(&self.db, self.patchset_id, &self.log_entries(&[])).await;
        }
    }

    async fn cleanup_attempt(&mut self) -> std::result::Result<(), Failure> {
        let stage = self.progress.stage;
        self.cleanup().await.map_err(|error| {
            warn!(
                "Cleanup failed for patchset {} after {stage:?}: {error:#}",
                self.patchset_id
            );
            Failure::Cleanup
        })
    }

    pub(super) async fn cleanup(&mut self) -> Result<()> {
        let _paused = self.budget.pause();
        let previous_stage = self.progress.stage;
        let previous_started = self.progress.stage_started_at;
        let result = tokio::time::timeout(self.cleanup_timeout, async {
            self.stage(Stage::CleaningUp).await;
            // No await separates taking ownership from entering remove.
            if let Some(worktree) = self.worktree.take() {
                worktree.remove().await?;
            }
            self.remote_writes.finish().await?;
            Ok(())
        })
        .await
        .map_err(|_| anyhow!("Preparation cleanup timed out"))?;
        if result.is_ok() {
            // The resumed attempt deadline must not attribute a later timeout
            // to cleanup that already completed within its separate budget.
            self.set_stage(previous_stage, previous_started);
        }
        result
    }

    fn finish(&mut self, status: Status) {
        self.progress.status = status;
        self.progress.finished_at = Some(chrono::Utc::now().timestamp());
        self.progress.retry_at = None;
    }
}

pub(super) struct PreparedPatchset {
    pub(super) diffs: Vec<PatchDiff>,
    pub(super) had_body: bool,
    pub(super) found_baseline: Option<(i64, GitWorktree, String)>,
    pub(super) patch_commits: HashMap<i64, String>,
    pub(super) failure_summaries: Vec<crate::email_text::ApplyFailureSummary>,
    pub(super) logs: String,
}

#[derive(Debug)]
enum Failure {
    TimedOut,
    Cleanup,
    Operation(Stage),
    Cancelled,
}

impl Failure {
    fn message(&self, state: &Preparation) -> String {
        match self {
            Self::TimedOut => format!(
                "Review preparation timed out after {} attempt{} ({}s per attempt).",
                state.progress.attempt,
                if state.progress.attempt == 1 { "" } else { "s" },
                state.progress.timeout_seconds
            ),
            Self::Cleanup => "Review preparation stopped because cleanup failed or timed out. No further attempts were started.".into(),
            Self::Operation(stage) => format!("Review preparation failed while {}.", stage.label().to_ascii_lowercase()),
            Self::Cancelled => "Review preparation was cancelled or superseded.".into(),
        }
    }
}

/// Own the attempt state outside timeout so cancellation does not drop its
/// worktree before the cleanup budget can be applied.
pub(super) async fn prepare_patchset(
    ctx: &ReviewContext,
    patchset: &PatchsetRow,
) -> Option<PreparedPatchset> {
    let mut state = Preparation::new(ctx, patchset.id);
    prepare_with_state(ctx, patchset, &mut state).await
}

async fn prepare_with_state(
    ctx: &ReviewContext,
    patchset: &PatchsetRow,
    state: &mut Preparation,
) -> Option<PreparedPatchset> {
    let writes = state.remote_writes.clone();
    match writes
        .scope(crate::git_cmd::with_isolated_processes(run_attempts(
            ctx, patchset, state,
        )))
        .await
    {
        Ok(Prepared {
            diffs,
            had_body,
            outcome,
        }) => {
            // The caller publishes these logs with the selected baseline or
            // the terminal application failure, never before either is visible.
            state.finish(if outcome.found.is_some() {
                Status::Ready
            } else {
                Status::NoBaseline
            });
            let found_baseline = outcome
                .found
                .and_then(|(id, sha)| state.worktree.take().map(|wt| (id, wt, sha)));
            Some(PreparedPatchset {
                diffs,
                had_body,
                found_baseline,
                patch_commits: outcome.patch_commits,
                failure_summaries: outcome.failure_summaries,
                logs: state.logs(),
            })
        }
        Err(failure) => {
            if !matches!(failure, Failure::Cancelled) {
                state.finish(Status::Failed);
                super::Reviewer::mark_patchset_failed_unless_cancelled(
                    &ctx.db,
                    patchset.id,
                    &failure.message(state),
                    Some(&state.logs()),
                )
                .await;
            } else {
                let _ = ctx.db.release_patchset_claim().await;
            }
            None
        }
    }
}

struct Prepared {
    diffs: Vec<PatchDiff>,
    had_body: bool,
    outcome: BaselineWorktreeOutcome,
}

async fn run_attempts(
    ctx: &ReviewContext,
    patchset: &PatchsetRow,
    state: &mut Preparation,
) -> std::result::Result<Prepared, Failure> {
    let budget = Duration::from_secs(state.progress.timeout_seconds);
    loop {
        state.require_active().await?;
        if state.progress.status == Status::RetryWaiting {
            state.progress.attempt += 1;
        }
        state.progress.status = Status::Running;
        state.progress.retry_at = None;
        state.progress.attempt_started_at = chrono::Utc::now().timestamp();
        state.budget.start(budget).map_err(|error| {
            warn!(
                "Cannot start preparation budget for patchset {}: {error:#}",
                patchset.id
            );
            Failure::Operation(state.progress.stage)
        })?;
        let timer = state.budget.clone();
        let result = tokio::select! {
            biased;
            _ = timer.expired() => None,
            result = prepare_once(ctx, patchset, state) => Some(result),
        };
        match result {
            Some(Ok(prepared)) => return Ok(prepared),
            Some(Err(error)) => {
                let stage = state.progress.stage;
                warn!("Review preparation failed at {stage:?}: {error:#}");
                if stage == Stage::CleaningUp {
                    return Err(Failure::Cleanup);
                }
                state.cleanup_attempt().await?;
                return Err(Failure::Operation(stage));
            }
            None => {
                let stage = state.progress.stage;
                state.progress.timed_out_attempts.push(TimedOutAttempt {
                    attempt: state.progress.attempt,
                    stage,
                    stage_label: stage.label(),
                    timed_out_at: chrono::Utc::now().timestamp(),
                });
                state.cleanup_attempt().await?;
                state.require_active().await?;
                if state.progress.attempt == state.progress.total_attempts {
                    return Err(Failure::TimedOut);
                }
                let delay = RETRY_DELAY * state.progress.attempt.min(6) as u32;
                state.progress.status = Status::RetryWaiting;
                state.progress.retry_at =
                    Some(chrono::Utc::now().timestamp() + delay.as_secs() as i64);
                state.persist().await;
                tokio::time::sleep(delay).await;
            }
        }
    }
}

async fn prepare_once(
    ctx: &ReviewContext,
    patchset: &PatchsetRow,
    state: &mut Preparation,
) -> Result<Prepared> {
    state.stage(Stage::LoadingInputs).await;
    let diffs = ctx.db.get_patch_diffs(patchset.id).await?;
    let mid = patchset
        .message_id
        .as_deref()
        .or_else(|| diffs.first().map(|p| p.6.as_str()));
    let body = match mid {
        Some(mid) => ctx.db.get_message_body(mid).await?,
        None => None,
    };
    let patchset_id = patchset.id;
    let forced = match patchset.baseline_id {
        Some(id) => ctx.db.get_baseline_commit(id).await?.and_then(|sha| {
            super::CommitId::parse(&sha).or_else(|| {
                warn!("Ignoring forced baseline of patchset {patchset_id}: not a commit ID");
                None
            })
        }),
        None => None,
    };
    state.stage(Stage::SelectingBaselines).await;
    let candidates = if let Some(commit) = forced {
        vec![super::BaselineResolution::Commit(commit)]
    } else {
        let mut files: Vec<_> = diffs
            .iter()
            .flat_map(|p| super::extract_files_from_diff(&p.2))
            .collect();
        files.sort();
        files.dedup();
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
        let mut recipients: Vec<String> = match ctx.db.get_patchset_gate_info(patchset_id).await {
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
            && let Some(mid) = mid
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
                &files,
                patchset.subject.as_deref().unwrap_or("Unknown"),
                body.as_deref(),
                policy.as_ref(),
                &recipients,
            )
            .await
    };
    let baseline_started = std::time::Instant::now();
    let outcome = super::Reviewer::prepare_baseline_attempts(
        ctx,
        patchset.id,
        &candidates,
        &diffs,
        patchset.message_id.as_deref(),
        body.as_deref(),
        state,
    )
    .await;
    crate::metrics::observe_git_op(
        crate::metrics::GitOpKind::Baseline,
        baseline_started.elapsed(),
    );
    Ok(Prepared {
        diffs,
        had_body: body.is_some(),
        outcome: outcome?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reviewer::tests::{FAIL_CLAIM_CHECK_AT, git_in, stale_head_context};
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    const DIFF: &str =
        "diff --git a/value b/value\n--- a/value\n+++ b/value\n@@ -1 +1 @@\n-old\n+new\n";

    struct Fixture {
        root: tempfile::TempDir,
        repo: PathBuf,
        ctx: ReviewContext,
        row: PatchsetRow,
        db: Arc<Database>,
    }

    async fn fixture(diff: &str, retries: u32) -> Result<Fixture> {
        series_fixture(&[diff], retries).await
    }

    async fn series_fixture(diffs: &[&str], retries: u32) -> Result<Fixture> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo)?;
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["config", "user.name", "Test"]);
        git_in(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("value"), "old\n")?;
        git_in(&repo, &["add", "value"]);
        git_in(&repo, &["commit", "-q", "-s", "-m", "base"]);
        let mut ctx = stale_head_context(root.path(), &repo).await?;
        ctx.settings.review.preparation_timeout_seconds = std::num::NonZeroU64::new(60).unwrap();
        ctx.settings.review.preparation_max_retries = retries;
        let db = ctx.db.clone();
        let base = crate::git_ops::get_commit_hash(&repo, "HEAD").await?;
        let bid = db.create_baseline(None, None, Some(&base)).await?;
        let thread = db
            .create_thread("prepare@example.com", "[PATCH] test", 1_000_000_000)
            .await?;
        db.create_message(
            "prepare@example.com",
            thread,
            None,
            "Test <test@example.com>",
            "[PATCH] test",
            1_000_000_000,
            diffs[0],
            "list@example.com",
            "",
            None,
            None,
        )
        .await?;
        let id = db
            .create_patchset(
                thread,
                None,
                "prepare@example.com",
                "[PATCH] test",
                "Test <test@example.com>",
                1_000_000_000,
                diffs.len() as u32,
                1,
                "list@example.com",
                "",
                None,
                1,
                Some(bid),
                false,
                None,
                None,
            )
            .await?
            .unwrap();
        db.create_patch(id, "prepare@example.com", 1, diffs[0])
            .await?;
        for (index, diff) in diffs.iter().enumerate().skip(1) {
            let mid = format!("prepare-{}@example.com", index + 1);
            db.create_message(
                &mid,
                thread,
                Some("prepare@example.com"),
                "Test <test@example.com>",
                "[PATCH] next",
                1_000_000_000,
                diff,
                "list@example.com",
                "",
                None,
                None,
            )
            .await?;
            db.create_patch(id, &mid, (index + 1) as u32, diff).await?;
        }
        db.update_patchset_status(id, "Pending").await?;
        let row = db
            .get_pending_patchsets(10)
            .await?
            .into_iter()
            .find(|p| p.id == id)
            .unwrap();
        let generation = db.claim_patchset_for_review_with_gen(id).await?.unwrap();
        ctx.db = Arc::new(db.with_patchset_claim(id, generation));
        Ok(Fixture {
            root,
            repo,
            ctx,
            row,
            db,
        })
    }

    fn stall_hook(f: &Fixture, once: bool) {
        let hook = f.repo.join(".git/hooks/applypatch-msg");
        let condition = if once {
            format!(
                "mkdir '{}' 2>/dev/null",
                f.root.path().join("once").display()
            )
        } else {
            "true".into()
        };
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" >> '{}'\nif {condition}; then\nprintf '%s\\n' \"$$\" >> '{}'\nprintf 'PRIVATE_TOKEN\\n' >&2\nexec sleep 300\nfi\nexit 0\n",
            f.root.path().join("paths").display(),
            f.root.path().join("pids").display()
        );
        crate::test_support::write_executable_script(&hook, &script);
    }

    fn progress(logs: &str) -> serde_json::Value {
        serde_json::from_str::<Vec<serde_json::Value>>(logs)
            .unwrap()
            .pop()
            .unwrap()["preparation"]
            .clone()
    }

    async fn stored(f: &Fixture) -> Result<serde_json::Value> {
        Ok(f.db
            .get_patchset_summary(f.row.id, None, None)
            .await?
            .unwrap())
    }

    async fn wait_for_lines(path: &Path, count: usize) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .count()
                < count
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn expire(budget: &AttemptBudget) {
        budget.0.send_replace(Deadline::Running(Instant::now()));
    }

    async fn assert_hook_exited(f: &Fixture) -> Result<()> {
        let pids = std::fs::read_to_string(f.root.path().join("pids"))?;
        for pid in pids.lines() {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let status = std::fs::read_to_string(format!("/proc/{pid}/stat"));
                    if match status {
                        Err(_) => true,
                        Ok(s) => s
                            .rsplit_once(") ")
                            .is_some_and(|(_, rest)| rest.starts_with('Z')),
                    } {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn applying_patches_is_published_once_for_a_multi_patch_series() -> Result<()> {
        let second = DIFF.replace("-old", "-new").replace("+new", "+final");
        let f = series_fixture(&[DIFF, &second], 0).await?;
        f.db.execute_batch(
            "CREATE TABLE preparation_writes (logs BLOB);
             CREATE TRIGGER record_preparation_write AFTER UPDATE OF baseline_logs ON patchsets
             BEGIN INSERT INTO preparation_writes VALUES (NEW.baseline_logs); END;",
        )
        .await?;
        let prepared = prepare_patchset(&f.ctx, &f.row).await.unwrap();
        assert_eq!(prepared.patch_commits.len(), 2);
        let (baseline_id, worktree, _) = prepared.found_baseline.unwrap();
        // A client must not stop polling before baseline details are visible.
        let before = f.db.get_patchset_preparation(f.row.id).await?.unwrap();
        assert_eq!(before["preparation"]["status"], "running");
        f.ctx
            .db
            .update_patchset_baseline_info(
                f.row.id,
                Some(baseline_id),
                Some("model"),
                Some("hash"),
                Some(&prepared.logs),
                Some("test"),
            )
            .await?;
        let after = f.db.get_patchset_preparation(f.row.id).await?.unwrap();
        assert_eq!(after["preparation"]["status"], "ready");
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("value"))?,
            "final\n"
        );
        worktree.remove().await?;

        let mut rows =
            f.db.conn
                .query("SELECT logs FROM preparation_writes", ())
                .await?;
        let mut application_updates = 0;
        while let Some(row) = rows.next().await? {
            let logs = crate::compression::get_compressed_string(&row, 0)?;
            let p = progress(&logs);
            assert_ne!(p["stage"], "applying_prerequisites");
            let entries: Vec<serde_json::Value> = serde_json::from_str(&logs)?;
            if p["status"] == "running" {
                // Even recording_baseline follows a completed attempt.
                assert_eq!(entries.len(), 1);
            } else {
                assert_eq!(entries[0]["status"], "Applied");
                assert_eq!(entries[1]["preparation"]["status"], "ready");
            }
            if p["stage"] == "applying_patches" && p["status"] == "running" {
                application_updates += 1;
            }
        }
        // A single transition keeps the stage's timestamp stable for the
        // whole application loop and avoids one database write per patch.
        assert_eq!(application_updates, 1);
        Ok(())
    }

    #[tokio::test]
    async fn timeout_retries_with_fresh_worktree_and_retains_history() -> Result<()> {
        let f = fixture(DIFF, 1).await?;
        stall_hook(&f, true);
        let mut state = Preparation::new(&f.ctx, f.row.id);
        let budget = state.budget.clone();
        let review = prepare_with_state(&f.ctx, &f.row, &mut state);
        let observe = async {
            wait_for_lines(&f.root.path().join("pids"), 1).await;
            let details = stored(&f).await?;
            let p = progress(details["baseline_logs"].as_str().unwrap());
            assert_eq!(p["stage"], "applying_patches");
            assert_eq!(p["status"], "running");
            // Progress must not wipe the explicit baseline supplied at ingestion.
            assert!(details["baseline"].is_object());
            // Expire only after observing the running hook and its progress.
            expire(&budget);
            Ok::<_, anyhow::Error>(())
        };
        let (result, observed) = tokio::join!(review, observe);
        observed?;
        let prepared = result.expect("second preparation succeeds");
        let p = progress(&prepared.logs);
        assert_eq!(p["status"], "ready", "{}", prepared.logs);
        assert_eq!(p["attempt"], 2);
        assert_eq!(p["timed_out_attempts"][0]["stage"], "applying_patches");
        assert!(!prepared.logs.contains("PRIVATE_TOKEN"));
        assert!(
            !prepared
                .logs
                .contains(&f.root.path().to_string_lossy().to_string())
        );
        let paths = std::fs::read_to_string(f.root.path().join("paths"))?;
        let paths: Vec<_> = paths.lines().collect();
        assert_eq!(paths.len(), 2);
        assert_ne!(paths[0], paths[1]);
        assert!(!Path::new(paths[0]).exists());
        let (_, worktree, _) = prepared.found_baseline.unwrap();
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("value"))?,
            "new\n"
        );
        worktree.remove().await?;
        assert_hook_exited(&f).await?;
        Ok(())
    }

    #[tokio::test]
    async fn post_preparation_claim_failure_retains_completed_logs() -> Result<()> {
        let f = fixture(DIFF, 0).await?;
        // The first two checks admit the review and its preparation attempt.
        // Fail the check after the selected baseline has been recorded.
        tokio::spawn(FAIL_CLAIM_CHECK_AT.scope(
            Cell::new(3),
            super::super::Reviewer::review_patchset_task(f.ctx.clone(), f.row.clone()),
        ))
        .await?;
        let details = stored(&f).await?;
        assert_eq!(details["status"], "Failed");
        assert!(
            details["failed_reason"]
                .as_str()
                .unwrap()
                .starts_with("Failed to verify the review claim after baseline preparation:")
        );
        let logs = details["baseline_logs"].as_str().unwrap();
        let entries: Vec<serde_json::Value> = serde_json::from_str(logs)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["status"], "Applied");
        let p = progress(logs);
        assert_eq!(p["status"], "ready");
        assert_eq!(p["stage"], "recording_baseline");
        assert!(p["finished_at"].is_i64());
        assert_eq!(
            std::fs::read_dir(f.root.path().join("worktrees"))?.count(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn claim_check_failures_do_not_relabel_a_timed_out_attempt() -> Result<()> {
        // Check both immediately after cleanup and after the retry backoff.
        for check in [2, 3] {
            let f = fixture(DIFF, 1).await?;
            stall_hook(&f, false);
            let mut state = Preparation::new(&f.ctx, f.row.id);
            let budget = state.budget.clone();
            let review = FAIL_CLAIM_CHECK_AT.scope(
                Cell::new(check),
                prepare_with_state(&f.ctx, &f.row, &mut state),
            );
            let timeout = async {
                wait_for_lines(&f.root.path().join("pids"), 1).await;
                expire(&budget);
            };
            let (result, ()) = tokio::join!(review, timeout);
            assert!(result.is_none());
            let details = stored(&f).await?;
            assert_eq!(details["status"], "Failed");
            assert_eq!(
                details["failed_reason"],
                "Review preparation failed while checking the review claim."
            );
            let p = progress(details["baseline_logs"].as_str().unwrap());
            assert_eq!(p["status"], "failed");
            assert_eq!(p["stage"], "checking_claim");
            assert_eq!(p["stage_label"], "Checking the review claim");
            assert_eq!(p["attempt"], 1);
            assert!(p["finished_at"].is_i64());
            assert!(p["retry_at"].is_null());
            let timeouts = p["timed_out_attempts"].as_array().unwrap();
            assert_eq!(timeouts.len(), 1);
            assert_eq!(timeouts[0]["attempt"], 1);
            assert_eq!(timeouts[0]["stage"], "applying_patches");
            assert_eq!(
                std::fs::read_to_string(f.root.path().join("pids"))?
                    .lines()
                    .count(),
                1
            );
            assert_eq!(
                std::fs::read_dir(f.root.path().join("worktrees"))?.count(),
                0
            );
            assert_hook_exited(&f).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn claim_check_timeout_has_its_own_stage() -> Result<()> {
        let f = fixture(DIFF, 0).await?;
        let mut state = Preparation::new(&f.ctx, f.row.id);
        state.stage(Stage::ApplyingPatches).await;
        // Hold the transaction lock so the liveness query cannot run.
        // Virtual time covers the claim-check deadline.
        let transaction = f.db.begin_immediate_transaction().await?;
        tokio::time::pause();
        let result = state.require_active().await;
        tokio::time::resume();
        transaction.commit().await?;
        assert!(matches!(
            result,
            Err(Failure::Operation(Stage::CheckingClaim))
        ));
        assert_eq!(state.progress.stage, Stage::CheckingClaim);
        assert_eq!(state.progress.stage_label, "Checking the review claim");
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_timeouts_fail_with_a_fixed_reason() -> Result<()> {
        for retries in [0, 1] {
            let f = fixture(DIFF, retries).await?;
            stall_hook(&f, false);
            let mut state = Preparation::new(&f.ctx, f.row.id);
            let budget = state.budget.clone();
            let expire_attempts = async {
                for attempt in 1..=retries + 1 {
                    wait_for_lines(&f.root.path().join("pids"), attempt as usize).await;
                    expire(&budget);
                }
            };
            let (result, ()) = tokio::join!(
                prepare_with_state(&f.ctx, &f.row, &mut state),
                expire_attempts
            );
            assert!(result.is_none());
            let details = stored(&f).await?;
            assert_eq!(details["status"], "Failed");
            assert_eq!(
                details["failed_reason"],
                format!(
                    "Review preparation timed out after {} attempt{} (60s per attempt).",
                    retries + 1,
                    if retries == 0 { "" } else { "s" }
                )
            );
            let p = progress(details["baseline_logs"].as_str().unwrap());
            assert_eq!(p["status"], "failed");
            assert_eq!(p["attempt"], retries + 1);
            assert_eq!(
                p["timed_out_attempts"].as_array().unwrap().len(),
                (retries + 1) as usize
            );
            assert!(!details.to_string().contains("PRIVATE_TOKEN"));
            assert_eq!(
                std::fs::read_dir(f.root.path().join("worktrees"))?.count(),
                0
            );
            assert_hook_exited(&f).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_application_failure_is_not_retried() -> Result<()> {
        let f = fixture(&DIFF.replace("-old", "-mismatch"), 3).await?;
        // Record the state a poll could see at every write, including the
        // transition from live progress to the final application failure.
        f.db.execute_batch(
            "CREATE TABLE preparation_writes (status TEXT, logs BLOB);
             CREATE TRIGGER record_preparation_write AFTER UPDATE ON patchsets
             BEGIN INSERT INTO preparation_writes VALUES (NEW.status, NEW.baseline_logs); END;",
        )
        .await?;
        tokio::spawn(crate::reviewer::Reviewer::review_patchset_task(
            f.ctx.clone(),
            f.row.clone(),
        ))
        .await?;
        let mut rows =
            f.db.conn
                .query("SELECT status, logs FROM preparation_writes", ())
                .await?;
        while let Some(row) = rows.next().await? {
            let logs = crate::compression::get_compressed_string(&row, 1)?;
            let status: String = row.get(0)?;
            let entries: Vec<serde_json::Value> = serde_json::from_str(&logs)?;
            if status == "Failed To Apply" {
                assert_eq!(entries[0]["status"], "Failed");
            } else {
                assert_eq!(entries.len(), 1);
            }
            assert_eq!(
                progress(&logs)["status"] == "no_baseline",
                status == "Failed To Apply"
            );
        }
        drop(rows);
        let details = stored(&f).await?;
        assert_eq!(details["status"], "Failed To Apply");
        assert!(details["baseline"].is_null());
        assert_eq!(details["model_name"], f.ctx.settings.ai.model);
        assert_eq!(details["provider"], f.ctx.settings.ai.provider);
        assert_eq!(details["prompts_git_hash"], env!("GIT_HASH"));
        let p = progress(details["baseline_logs"].as_str().unwrap());
        assert_eq!(p["status"], "no_baseline");
        assert_eq!(p["attempt"], 1);
        assert_eq!(p["timed_out_attempts"], serde_json::json!([]));
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_budget_includes_the_worktree_lock() -> Result<()> {
        let f = fixture(DIFF, 1).await?;
        let mut preparation = Preparation::unreported(&f.ctx, f.row.id);
        preparation.cleanup_timeout = Duration::from_millis(20);
        let mut worktree = GitWorktree::new(&f.repo, "HEAD", None).await?;
        let path = worktree.path.clone();
        // Finish blocking-pool deletion before testing the metadata-lock wait.
        worktree.remove_directory().await?;
        preparation.worktree = Some(worktree);
        let lock = crate::git_ops::get_worktree_lock();
        let guard = lock.lock().await;
        assert!(preparation.cleanup().await.is_err());
        assert_eq!(preparation.progress.stage, Stage::CleaningUp);
        drop(guard);
        crate::git_ops::prune_worktrees(&f.repo).await?;
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn candidate_cleanup_cannot_be_interrupted_by_the_attempt_deadline() -> Result<()> {
        let f = fixture(DIFF, 1).await?;
        let mut state = Preparation::unreported(&f.ctx, f.row.id);
        state.progress.stage = Stage::ApplyingPatches;
        let mut worktree = GitWorktree::new(&f.repo, "HEAD", None).await?;
        worktree.remove_directory().await?;
        state.worktree = Some(worktree);
        let lock = crate::git_ops::get_worktree_lock();
        let guard = lock.lock().await;
        state.budget.start(Duration::from_secs(60))?;
        let timer = state.budget.clone();
        // All filesystem deletion is finished; only the controlled lock wait
        // remains when virtual time crosses the preparation deadline.
        tokio::time::pause();
        let cleanup = async {
            tokio::select! {
                biased;
                _ = timer.expired() => panic!("attempt interrupted cleanup"),
                result = state.cleanup() => result,
            }
        };
        let release = async {
            tokio::task::yield_now().await;
            assert!(matches!(*timer.0.borrow(), Deadline::Paused));
            tokio::time::advance(Duration::from_secs(61)).await;
            tokio::time::resume();
            drop(guard);
        };
        let (result, ()) = tokio::join!(cleanup, release);
        result?;
        assert_eq!(state.progress.stage, Stage::ApplyingPatches);
        assert!(state.worktree.is_none());
        assert!(
            matches!(*timer.0.borrow(), Deadline::Running(deadline) if deadline > Instant::now())
        );
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_failure_stops_timeout_retries() -> Result<()> {
        let f = fixture(DIFF, 3).await?;
        stall_hook(&f, false);
        let mut state = Preparation::new(&f.ctx, f.row.id);
        let budget = state.budget.clone();
        let review = prepare_with_state(&f.ctx, &f.row, &mut state);
        let obstruct_cleanup = async {
            wait_for_lines(&f.root.path().join("pids"), 1).await;
            let paths = std::fs::read_to_string(f.root.path().join("paths"))?;
            let path = Path::new(paths.lines().next().unwrap());
            std::fs::remove_dir_all(path)?;
            std::fs::write(path, b"not a directory")?;
            expire(&budget);
            Ok::<_, anyhow::Error>(())
        };
        let (prepared, obstructed) = tokio::join!(review, obstruct_cleanup);
        obstructed?;
        assert!(prepared.is_none());
        let details = stored(&f).await?;
        assert_eq!(details["status"], "Failed");
        assert_eq!(
            details["failed_reason"],
            Failure::Cleanup.message(&Preparation::new(&f.ctx, f.row.id))
        );
        let p = progress(details["baseline_logs"].as_str().unwrap());
        assert_eq!(p["status"], "failed");
        assert_eq!(p["attempt"], 1);
        assert_eq!(
            std::fs::read_to_string(f.root.path().join("paths"))?
                .lines()
                .count(),
            1
        );
        assert_hook_exited(&f).await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_claim_check_before_retry_keeps_the_previous_attempt_count() -> Result<()> {
        let f = fixture(DIFF, 1).await?;
        let mut state = Preparation::new(&f.ctx, f.row.id);
        state.stage(Stage::ApplyingPatches).await;
        state.progress.status = Status::RetryWaiting;
        // Make the claim query fail in this fixture's private database.
        f.db.execute_batch("ALTER TABLE meta RENAME TO unavailable_meta")
            .await?;
        let failure = run_attempts(&f.ctx, &f.row, &mut state)
            .await
            .err()
            .unwrap();
        assert_eq!(
            failure.message(&state),
            "Review preparation failed while checking the review claim."
        );
        let p = progress(&state.logs());
        assert_eq!(p["stage"], "checking_claim");
        assert_eq!(p["stage_label"], "Checking the review claim");
        assert_eq!(p["attempt"], 1);
        Ok(())
    }

    #[tokio::test]
    async fn baseline_recording_error_is_a_preparation_failure() -> Result<()> {
        let f = fixture(DIFF, 3).await?;
        // Even if every best-effort progress write fails, the reason and
        // final logs must be recorded together.
        f.db.execute_batch(
            "CREATE TRIGGER reject_progress BEFORE UPDATE OF baseline_logs ON patchsets
             WHEN NEW.status = 'In Review' BEGIN SELECT RAISE(FAIL, 'progress unavailable'); END;
             CREATE TRIGGER reject_baseline BEFORE INSERT ON baselines
            BEGIN SELECT RAISE(FAIL, 'PRIVATE_DATABASE_DIAGNOSTIC'); END;",
        )
        .await?;
        assert!(prepare_patchset(&f.ctx, &f.row).await.is_none());
        let details = stored(&f).await?;
        assert_eq!(details["status"], "Failed");
        assert_eq!(
            details["failed_reason"],
            "Review preparation failed while recording the selected baseline."
        );
        assert_eq!(
            progress(details["baseline_logs"].as_str().unwrap())["status"],
            "failed"
        );
        assert!(!details.to_string().contains("PRIVATE_DATABASE_DIAGNOSTIC"));
        assert_eq!(
            std::fs::read_dir(f.root.path().join("worktrees"))?.count(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn new_claims_and_requeues_clear_old_preparation_results() -> Result<()> {
        let f = fixture(DIFF, 0).await?;
        let id = f.row.id;
        let ready = r#"[{"preparation":{"status":"ready"}}]"#;
        f.ctx.db.update_patchset_preparation_logs(id, ready).await?;
        f.db.rerun_patchset(id).await?;
        assert!(stored(&f).await?["baseline_logs"].is_null());

        // Pending rows from an older daemon can still carry ready logs.
        f.db.execute(
            "UPDATE patchsets SET baseline_logs = ? WHERE id = ?",
            libsql::params![ready, id],
        )
        .await?;
        let generation = f.db.claim_patchset_for_review_with_gen(id).await?.unwrap();
        assert!(f.db.get_patchset_preparation(id).await?.unwrap()["preparation"].is_null());
        assert!(
            !f.ctx
                .db
                .complete_patchset_review_with_logs(id, "Failed", Some("stale"), Some("[]"))
                .await?
        );
        let worker = f.db.with_patchset_claim(id, generation);
        worker.update_patchset_preparation_logs(id, ready).await?;
        worker
            .complete_patchset_review(id, "Failed", Some("old failure"))
            .await?;
        assert_eq!(stored(&f).await?["baseline_logs"], ready);
        let generation = f.db.enter_patchset_review_with_gen(id).await?.unwrap();
        let details = stored(&f).await?;
        assert!(details["baseline_logs"].is_null());
        assert!(details["failed_reason"].is_null());
        assert!(details["baseline"].is_object());

        f.db.with_patchset_claim(id, generation)
            .update_patchset_preparation_logs(id, ready)
            .await?;
        f.db.reset_reviewing_status().await?;
        let details = stored(&f).await?;
        assert_eq!(details["status"], "Pending");
        assert!(details["baseline_logs"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_and_replacement_prevent_retries_and_stale_progress() -> Result<()> {
        for replace in [false, true] {
            let f = fixture(DIFF, 1).await?;
            stall_hook(&f, false);
            let mut state = Preparation::new(&f.ctx, f.row.id);
            let budget = state.budget.clone();
            let review = prepare_with_state(&f.ctx, &f.row, &mut state);
            let cancel = async {
                wait_for_lines(&f.root.path().join("pids"), 1).await;
                if replace {
                    f.db.rerun_patchset(f.row.id).await?;
                    let generation =
                        f.db.claim_patchset_for_review_with_gen(f.row.id)
                            .await?
                            .unwrap();
                    f.db.with_patchset_claim(f.row.id, generation)
                        .update_patchset_preparation_logs(f.row.id, "[]")
                        .await?;
                } else {
                    f.db.cancel_patchset(f.row.id, true).await?;
                }
                expire(&budget);
                Ok::<_, anyhow::Error>(())
            };
            let (result, cancelled) = tokio::join!(review, cancel);
            cancelled?;
            assert!(result.is_none());
            let details = stored(&f).await?;
            assert_eq!(
                details["status"],
                if replace { "In Review" } else { "Cancelled" }
            );
            if replace {
                assert_eq!(details["baseline_logs"], "[]");
            }
            assert_eq!(
                std::fs::read_to_string(f.root.path().join("paths"))?
                    .lines()
                    .count(),
                1
            );
            assert_hook_exited(&f).await?;
        }
        Ok(())
    }
}
