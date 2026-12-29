use crate::ai::AiProvider;
use crate::api::BugInput;
use crate::db::{AttributedSubsystem, Database, SubsystemSource};
use crate::toolbox::ToolBox;
use crate::worker::review_jobs;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

/// How long a claim stays valid without being renewed.
///
/// This is deliberately far shorter than an analysis takes. The worker renews
/// the lease while it works, so the value only has to outlast a renewal
/// interval, and a worker that dies is noticed in minutes rather than after a
/// whole pipeline's worth of time.
const BUG_LEASE_TTL_SECONDS: i64 = 300;
/// How often a running analysis pushes its lease forward. Comfortably shorter
/// than the lease so that one failed renewal does not forfeit the claim.
const BUG_LEASE_RENEW_INTERVAL_SECONDS: u64 = 60;
const BUG_MAX_ATTEMPTS: i64 = 3;

/// Drops whichever future remains when analysis finishes or ownership is lost.
async fn run_while_leased<T>(
    analysis: impl std::future::Future<Output = T>,
    lease: impl std::future::Future<Output = ()>,
) -> Option<T> {
    tokio::select! {
        result = analysis => Some(result),
        () = lease => None,
    }
}

/// Retries transient renewal errors only within the last confirmed lease.
async fn maintain_lease(
    db: &Database,
    bug_id: i64,
    owner: &str,
    lease_ttl_seconds: i64,
    mut deadline: tokio::time::Instant,
) {
    let renew_interval_secs = ((clamp_lease_ttl_seconds(lease_ttl_seconds) as u64) / 3)
        .clamp(1, BUG_LEASE_RENEW_INTERVAL_SECONDS);
    loop {
        let renewal = tokio::time::timeout_at(deadline, async {
            sleep(Duration::from_secs(renew_interval_secs)).await;
            let started = tokio::time::Instant::now();
            (
                started,
                db.renew_bug_lease(bug_id, owner, lease_ttl_seconds).await,
            )
        })
        .await;
        match renewal {
            Ok((started, Ok(true))) => deadline = lease_deadline(started, lease_ttl_seconds),
            Ok((_, Ok(false))) | Err(_) => return,
            Ok((_, Err(e))) => error!("Failed to renew the lease on bug {}: {}", bug_id, e),
        }
    }
}

const MAX_BUG_LEASE_TTL_SECONDS: i64 = 86_400;

fn clamp_lease_ttl_seconds(lease_ttl_seconds: i64) -> i64 {
    lease_ttl_seconds.clamp(2, MAX_BUG_LEASE_TTL_SECONDS)
}

fn lease_deadline(started: tokio::time::Instant, lease_ttl_seconds: i64) -> tokio::time::Instant {
    // SQLite expiry is measured in whole seconds. Stop conservatively before
    // the stored expiry even when the claim starts near a second boundary.
    let secs = clamp_lease_ttl_seconds(lease_ttl_seconds)
        .saturating_sub(1)
        .max(1) as u64;
    started + Duration::from_secs(secs)
}

fn new_claim_id(worker_id: &str) -> String {
    format!("{}:{:032x}", worker_id, fastrand::u128(..))
}

const FIX_CHECK_SCAN_CHUNK_SIZE: usize = 250;
const MAX_FIX_CHECK_SCAN_CHUNKS: usize = 80;
const MAX_CACHED_RANGES_PER_SWEEP: usize = 64;

enum FixCheckClassification {
    Untouched,
    NeedsLlm(Vec<String>),
    SkipAndTouch,
    DeferredForNextSweep,
}

#[derive(Clone, Copy)]
enum SecurityLeasePolicy {
    KeepOuterLease,
    ReleaseWithBackoff,
    ReleaseImmediate,
}

impl SecurityLeasePolicy {
    const fn releases_on_finish(self) -> bool {
        matches!(self, Self::ReleaseWithBackoff | Self::ReleaseImmediate)
    }

    const fn failure_cooldown_secs(self) -> Option<i64> {
        match self {
            Self::KeepOuterLease => None,
            Self::ReleaseWithBackoff => Some(60),
            Self::ReleaseImmediate => Some(0),
        }
    }
}

#[derive(Clone)]
pub struct BugWorker {
    db: Arc<Database>,
    provider: Arc<dyn AiProvider>,
    repo_path: String,
    project: crate::project::ProjectId,
    settings: crate::settings::LinuxBugSettings,
    effort: Option<crate::ai::EffortMode>,
    max_interactions: usize,
    min_severity: Option<crate::db::SeverityFloor>,
    spec_corpus: Option<Arc<crate::toolbox::spec_tools::IndexedSpecCorpus>>,
    /// Identifies this worker in the lease it takes, so that a lease which
    /// never gets released can be traced back to a process.
    worker_id: String,
}

impl BugWorker {
    pub fn new(db: Arc<Database>, provider: Arc<dyn AiProvider>, repo_path: String) -> Self {
        let db = Arc::new(db.with_bug_actor("system", "sashiko:linux_bug", None));
        Self {
            db,
            provider,
            repo_path,
            project: crate::project::ProjectId::Linux,
            settings: crate::settings::LinuxBugSettings {
                lease_ttl_seconds: BUG_LEASE_TTL_SECONDS,
                max_attempts: BUG_MAX_ATTEMPTS,
                ..Default::default()
            },
            effort: None,
            max_interactions: crate::workflows::linux_bug::DEFAULT_SECURITY_EVAL_MAX_TURNS,
            min_severity: None,
            spec_corpus: None,
            worker_id: format!(
                "{}:{}",
                std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown-host".to_string()),
                std::process::id()
            ),
        }
    }

    pub fn with_project(mut self, project: crate::project::ProjectId) -> Self {
        self.project = project;
        let bug_tool = match project {
            crate::project::ProjectId::Linux => "sashiko:linux_bug",
            crate::project::ProjectId::Sashiko => "sashiko:sashiko_bug",
            crate::project::ProjectId::Gcc => "sashiko:gcc_bug",
            crate::project::ProjectId::Qemu => "sashiko:qemu_bug",
            crate::project::ProjectId::Zephyr => "sashiko:zephyr_bug",
            crate::project::ProjectId::E2fsprogs => "sashiko:e2fsprogs_bug",
            crate::project::ProjectId::Llvm => "sashiko:llvm_bug",
            crate::project::ProjectId::BinutilsGdb => "sashiko:binutils_gdb_bug",
            crate::project::ProjectId::Openjdk => "sashiko:openjdk_bug",
            crate::project::ProjectId::Cpython => "sashiko:cpython_bug",
        };
        self.db = Arc::new(self.db.with_bug_actor("system", bug_tool, None));
        self
    }

    pub fn with_settings(mut self, settings: crate::settings::LinuxBugSettings) -> Self {
        self.settings = settings;
        self
    }

    pub fn with_effort(mut self, effort: Option<crate::ai::EffortMode>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_max_interactions(mut self, max_interactions: usize) -> Self {
        self.max_interactions = max_interactions.max(1);
        self
    }

    pub fn with_min_severity(mut self, min_severity: Option<crate::db::SeverityFloor>) -> Self {
        self.min_severity = min_severity;
        self
    }

    pub fn with_spec_corpus(
        mut self,
        spec_corpus: Option<Arc<crate::toolbox::spec_tools::IndexedSpecCorpus>>,
    ) -> Self {
        self.spec_corpus = spec_corpus;
        self
    }

    fn build_verification_toolbox(&self, discovered_in_commit: Option<&str>) -> ToolBox {
        let mut base_tb = ToolBox::new(std::path::PathBuf::from(&self.repo_path));
        if let Some(sha) = discovered_in_commit {
            base_tb.set_virtual_head(sha.to_string());
        }
        // Attach the corpus unconditionally here; `process_issue_worker_with_min_severity`
        // hides `spec_*` from normalization/tracing and scopes verification tools after
        // resolving stack-trace paths, file renames, and normalized `verified_files`.
        if let Some(ref corpus) = self.spec_corpus {
            base_tb.enable_spec_tools(Arc::clone(corpus));
        }
        base_tb
    }
    /// Runs a bounded two-phase sweep checking whether open bugs have been
    /// fixed in the upstream mainline tree:
    /// 1. Phase 1 scans open bugs in chunks using keyset pagination and an
    ///    in-memory `CommitRangeIndex`, batch-advancing all bugs with zero
    ///    candidate commits without consuming `fix_check_batch_size`.
    /// 2. Phase 2 claims and runs LLM verification for up to
    ///    `fix_check_batch_size` bugs that have candidate commits.
    pub async fn check_open_bugs_upstream(&self) -> usize {
        if !self.settings.fix_check_enabled {
            return 0;
        }
        let batch_size = self.settings.fix_check_batch_size;
        if batch_size == 0 {
            return 0;
        }
        let repo_path = std::path::Path::new(&self.repo_path);
        let Some(mainline_sha) =
            crate::workflows::linux_bug::resolve_mainline_sha(repo_path, self.project).await
        else {
            warn!(
                "Skipping upstream bug fix check: could not resolve mainline tree SHA in {}",
                self.repo_path
            );
            return 0;
        };

        let (advanced_without_llm, llm_queue) = self
            .sweep_zero_token_fix_checks(repo_path, &mainline_sha, batch_size)
            .await;
        if advanced_without_llm > 0 {
            info!(
                "Advanced {} open bug(s) verified_on_sha to {} via zero-token git pre-filter",
                advanced_without_llm, mainline_sha
            );
        }

        let lease_ttl_seconds = clamp_lease_ttl_seconds(self.settings.lease_ttl_seconds);
        let mut llm_checked = 0;
        if !llm_queue.is_empty() {
            debug!(
                "Evaluating {} open bug(s) with candidate commits (batch limit {}) against mainline SHA {}...",
                llm_queue.len(),
                batch_size,
                mainline_sha
            );
        }
        for (bug_id, precomputed_candidates) in llm_queue {
            if self
                .verify_single_bug_upstream(
                    repo_path,
                    &mainline_sha,
                    lease_ttl_seconds,
                    bug_id,
                    precomputed_candidates,
                )
                .await
            {
                llm_checked += 1;
            }
        }

        advanced_without_llm + llm_checked
    }

    async fn sweep_zero_token_fix_checks(
        &self,
        repo_path: &std::path::Path,
        mainline_sha: &str,
        batch_size: usize,
    ) -> (usize, Vec<(i64, Option<Vec<String>>)>) {
        let mut range_cache: std::collections::HashMap<
            String,
            crate::workflows::linux_bug::CommitRangeLookup,
        > = std::collections::HashMap::new();
        let mut llm_queue: Vec<(i64, Option<Vec<String>>)> = Vec::new();
        let mut cursor: Option<(i64, i64)> = None;
        let mut total_advanced = 0usize;

        for _ in 0..MAX_FIX_CHECK_SCAN_CHUNKS {
            let chunk = match self
                .db
                .list_open_bugs_for_fix_check(mainline_sha, cursor, FIX_CHECK_SCAN_CHUNK_SIZE)
                .await
            {
                Ok(c) if c.is_empty() => break,
                Ok(c) => c,
                Err(e) => {
                    error!(
                        "Failed to list open bugs for upstream fix check at {}: {}",
                        mainline_sha, e
                    );
                    break;
                }
            };
            cursor = chunk.last().map(|b| (b.updated_at, b.id));

            let mut untouched: Vec<(crate::project::ProjectId, Vec<crate::db::Bug>)> =
                crate::project::ProjectId::ALL
                    .iter()
                    .map(|project| (*project, Vec::new()))
                    .collect();
            let mut skipped_ids = Vec::new();

            for bug in chunk {
                let classification = if llm_queue.len() >= batch_size {
                    Self::classify_bug_from_cached_index(mainline_sha, &bug, &range_cache)
                } else {
                    self.classify_bug_for_fix_check(repo_path, mainline_sha, &bug, &mut range_cache)
                        .await
                };
                match classification {
                    FixCheckClassification::SkipAndTouch => skipped_ids.push(bug.id),
                    FixCheckClassification::DeferredForNextSweep => {}
                    FixCheckClassification::Untouched => {
                        let proj = crate::workflows::linux_bug::infer_project_from_bug_or_tool(
                            Some(&bug.bugid),
                            None,
                            self.project,
                        );
                        if let Some((_, bugs)) = untouched.iter_mut().find(|(p, _)| *p == proj) {
                            bugs.push(bug);
                        }
                    }
                    FixCheckClassification::NeedsLlm(candidates) => {
                        llm_queue.push((bug.id, Some(candidates)));
                    }
                }
            }

            total_advanced += self
                .flush_zero_token_chunk(mainline_sha, &untouched, &skipped_ids)
                .await;

            if llm_queue.len() >= batch_size {
                break;
            }
        }

        (total_advanced, llm_queue)
    }

    fn classify_bug_from_cached_index(
        mainline_sha: &str,
        bug: &crate::db::Bug,
        range_cache: &std::collections::HashMap<
            String,
            crate::workflows::linux_bug::CommitRangeLookup,
        >,
    ) -> FixCheckClassification {
        let Some(prev_sha) = bug.verified_on_sha() else {
            return FixCheckClassification::SkipAndTouch;
        };
        let prev_trimmed = prev_sha.trim();
        if prev_trimmed.is_empty() || prev_trimmed == mainline_sha {
            return FixCheckClassification::Untouched;
        }
        let files = crate::workflows::linux_bug::extract_bug_files(bug);
        if files.is_empty() {
            return FixCheckClassification::SkipAndTouch;
        }
        let intro_sha = bug.introducing_commit_sha();
        match range_cache.get(prev_trimmed) {
            Some(crate::workflows::linux_bug::CommitRangeLookup::NotAncestor) => {
                FixCheckClassification::SkipAndTouch
            }
            Some(crate::workflows::linux_bug::CommitRangeLookup::Indexed(index)) => {
                match index.find_candidates(&files, intro_sha.as_deref()) {
                    None => FixCheckClassification::SkipAndTouch,
                    Some(c) if c.is_empty() => FixCheckClassification::Untouched,
                    Some(_) => FixCheckClassification::DeferredForNextSweep,
                }
            }
            Some(crate::workflows::linux_bug::CommitRangeLookup::TooLarge) | None => {
                FixCheckClassification::DeferredForNextSweep
            }
        }
    }

    async fn classify_bug_for_fix_check(
        &self,
        repo_path: &std::path::Path,
        mainline_sha: &str,
        bug: &crate::db::Bug,
        range_cache: &mut std::collections::HashMap<
            String,
            crate::workflows::linux_bug::CommitRangeLookup,
        >,
    ) -> FixCheckClassification {
        let Some(prev_sha) = bug.verified_on_sha() else {
            return FixCheckClassification::SkipAndTouch;
        };
        let prev_trimmed = prev_sha.trim();
        if prev_trimmed.is_empty() || prev_trimmed == mainline_sha {
            return FixCheckClassification::Untouched;
        }
        let files = crate::workflows::linux_bug::extract_bug_files(bug);
        if files.is_empty() {
            return FixCheckClassification::SkipAndTouch;
        }
        let intro_sha = bug.introducing_commit_sha();

        if !range_cache.contains_key(prev_trimmed)
            && range_cache.len() < MAX_CACHED_RANGES_PER_SWEEP
        {
            let lookup = match crate::workflows::linux_bug::build_commit_range_index(
                repo_path,
                prev_trimmed,
                mainline_sha,
            )
            .await
            {
                Ok(l) => l,
                Err(e) => {
                    warn!(
                        "Failed to build commit range index for {}..{}: {}",
                        prev_trimmed, mainline_sha, e
                    );
                    crate::workflows::linux_bug::CommitRangeLookup::TooLarge
                }
            };
            range_cache.insert(prev_trimmed.to_string(), lookup);
        }

        match range_cache.get(prev_trimmed) {
            Some(crate::workflows::linux_bug::CommitRangeLookup::NotAncestor) => {
                FixCheckClassification::SkipAndTouch
            }
            Some(crate::workflows::linux_bug::CommitRangeLookup::Indexed(index)) => {
                match index.find_candidates(&files, intro_sha.as_deref()) {
                    None => FixCheckClassification::SkipAndTouch,
                    Some(c) if c.is_empty() => FixCheckClassification::Untouched,
                    Some(c) => FixCheckClassification::NeedsLlm(c),
                }
            }
            Some(crate::workflows::linux_bug::CommitRangeLookup::TooLarge) | None => {
                match crate::workflows::linux_bug::find_candidate_fix_commits(
                    repo_path,
                    prev_trimmed,
                    mainline_sha,
                    &files,
                    intro_sha.as_deref(),
                )
                .await
                {
                    Ok(None) => FixCheckClassification::SkipAndTouch,
                    Ok(Some(c)) if c.is_empty() => FixCheckClassification::Untouched,
                    Ok(Some(c)) => FixCheckClassification::NeedsLlm(c),
                    Err(e) => {
                        warn!(
                            "Failed to query candidate fix commits for bug {} in {}..{}: {}",
                            bug.bugid, prev_trimmed, mainline_sha, e
                        );
                        FixCheckClassification::SkipAndTouch
                    }
                }
            }
        }
    }

    // Each Sashiko deployment instance tracks a single project repository
    // (`self.repo_path`) whose upstream mainline HEAD is `mainline_sha`; bugs
    // are grouped by project prefix solely to record the matching audit_tool.
    async fn flush_zero_token_chunk(
        &self,
        mainline_sha: &str,
        untouched: &[(crate::project::ProjectId, Vec<crate::db::Bug>)],
        skipped_ids: &[i64],
    ) -> usize {
        let mut advanced = 0usize;
        for (project, bugs) in untouched {
            if bugs.is_empty() {
                continue;
            }
            let db = self.db.with_bug_actor(
                "sashiko",
                crate::workflows::linux_bug::fix_check_tool(*project),
                None,
            );
            match db
                .advance_open_bugs_without_llm_batch(bugs, mainline_sha)
                .await
            {
                Ok(n) => advanced += n,
                Err(e) => warn!(
                    "Failed to batch-advance untouched {} bugs: {}",
                    project.display_name(),
                    e
                ),
            }
        }
        if !skipped_ids.is_empty()
            && let Err(e) = self.db.touch_open_bugs_fix_check_batch(skipped_ids).await
        {
            warn!("Failed to batch-touch skipped fix-check bugs: {}", e);
        }
        advanced
    }

    async fn verify_single_bug_upstream(
        &self,
        repo_path: &std::path::Path,
        mainline_sha: &str,
        lease_ttl_seconds: i64,
        bug_id: i64,
        precomputed_candidates: Option<Vec<String>>,
    ) -> bool {
        let claim_id = new_claim_id(&self.worker_id);
        let claim_started = tokio::time::Instant::now();
        let bug = match self
            .db
            .claim_specific_open_bug_for_fix_check(
                bug_id,
                mainline_sha,
                &claim_id,
                lease_ttl_seconds,
            )
            .await
        {
            Ok(Some(b)) => b,
            Ok(None) => return false,
            Err(e) => {
                error!(
                    "Failed to claim open bug #{} for upstream fix check at {}: {}",
                    bug_id, mainline_sha, e
                );
                return false;
            }
        };

        let effective_project = crate::workflows::linux_bug::infer_project_from_bug_or_tool(
            Some(&bug.bugid),
            None,
            self.project,
        );
        let scoped_db = self.db.with_bug_claim(bug.id, &claim_id);
        let Some(res) = run_while_leased(
            crate::workflows::linux_bug::check_bug_fixed_upstream_with_candidates(
                self.provider.as_ref(),
                repo_path,
                &scoped_db,
                &bug,
                mainline_sha,
                effective_project,
                precomputed_candidates,
            ),
            maintain_lease(
                &scoped_db,
                bug.id,
                &claim_id,
                lease_ttl_seconds,
                lease_deadline(claim_started, lease_ttl_seconds),
            ),
        )
        .await
        else {
            warn!(
                "Stopping upstream fix check for bug {} after losing its lease",
                bug.bugid
            );
            return false;
        };

        match res {
            Ok(outcome) => {
                match outcome {
                    crate::workflows::linux_bug::UpstreamFixCheckOutcome::FixedUpstream {
                        fixing_commit_sha,
                        ..
                    } => {
                        info!(
                            "Marked open bug {} as fixed upstream by commit {}",
                            bug.bugid, fixing_commit_sha
                        );
                    }
                    crate::workflows::linux_bug::UpstreamFixCheckOutcome::AdvancedWithoutLlm {
                        ..
                    } => {
                        debug!(
                            "Advanced open bug {} verified_on_sha to {} (0 commits touched affected files)",
                            bug.bugid, mainline_sha
                        );
                    }
                    crate::workflows::linux_bug::UpstreamFixCheckOutcome::StillPresentAfterLlm {
                        ..
                    } => {
                        debug!(
                            "Open bug {} confirmed still present at {}",
                            bug.bugid, mainline_sha
                        );
                    }
                    _ => {}
                }
                true
            }
            Err(e) => {
                warn!("Upstream fix check failed for bug {}: {}", bug.bugid, e);
                if let Err(db_err) = scoped_db.touch_bug_fix_check_timestamp(bug.id).await {
                    warn!(
                        "Failed to update fix check timestamp for bug {}: {}",
                        bug.bugid, db_err
                    );
                }
                false
            }
        }
    }

    fn security_eval_tool_name(project: crate::project::ProjectId) -> &'static str {
        match project {
            crate::project::ProjectId::Linux => "sashiko:linux_bug:security_eval",
            crate::project::ProjectId::Sashiko => "sashiko:sashiko_bug:security_eval",
            crate::project::ProjectId::Gcc => "sashiko:gcc_bug:security_eval",
            crate::project::ProjectId::Qemu => "sashiko:qemu_bug:security_eval",
            crate::project::ProjectId::Zephyr => "sashiko:zephyr_bug:security_eval",
            crate::project::ProjectId::E2fsprogs => "sashiko:e2fsprogs_bug:security_eval",
            crate::project::ProjectId::Llvm => "sashiko:llvm_bug:security_eval",
            crate::project::ProjectId::BinutilsGdb => "sashiko:binutils_gdb_bug:security_eval",
            crate::project::ProjectId::Openjdk => "sashiko:openjdk_bug:security_eval",
            crate::project::ProjectId::Cpython => "sashiko:cpython_bug:security_eval",
        }
    }

    /// Evaluates up to `max_bugs` canonical bugs queued or pending security
    /// scoring, running up to `concurrency` evaluations in parallel and
    /// returning `(succeeded, failed)`.
    pub async fn evaluate_bugs_security_batch(
        &self,
        max_bugs: usize,
        concurrency: usize,
    ) -> (usize, usize) {
        if max_bugs == 0 {
            return (0, 0);
        }
        let worker_concurrency = concurrency.max(1).min(max_bugs);
        let lease_ttl_seconds = clamp_lease_ttl_seconds(self.settings.lease_ttl_seconds);
        let max_attempts = self.settings.max_attempts.max(1);
        let repo_path = std::path::PathBuf::from(&self.repo_path);
        let cached_tm = if !self.repo_path.is_empty() && repo_path.exists() {
            crate::threat_model::KernelThreatModel::load(&repo_path)
                .await
                .map(Arc::new)
        } else {
            None
        };

        let claimed_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let succeeded = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let failed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // Dropping the command must cancel the claim loops before provider
        // shutdown wakes them with errors. Dropping JoinHandles detaches them.
        let mut handles = tokio::task::JoinSet::new();
        for _ in 0..worker_concurrency {
            let worker = self.clone();
            let repo = repo_path.clone();
            let tm = cached_tm.clone();
            let claimed_counter = Arc::clone(&claimed_counter);
            let succeeded = Arc::clone(&succeeded);
            let failed = Arc::clone(&failed);

            handles.spawn(review_jobs::track(async move {
                loop {
                    let prev = claimed_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if prev >= max_bugs {
                        break;
                    }
                    let claim_id = new_claim_id(&worker.worker_id);
                    let claim_started = tokio::time::Instant::now();
                    let bug = match worker
                        .db
                        .claim_bug_for_security_eval(&claim_id, lease_ttl_seconds, max_attempts)
                        .await
                    {
                        Ok(Some(b)) => b,
                        Ok(None) => break,
                        Err(e) => {
                            error!("Failed to claim bug for security evaluation: {}", e);
                            failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                    };

                    if worker
                        .run_claimed_security_eval(
                            &bug,
                            &claim_id,
                            claim_started,
                            lease_ttl_seconds,
                            &repo,
                            tm.as_deref(),
                            SecurityLeasePolicy::ReleaseWithBackoff,
                        )
                        .await
                        .is_some()
                    {
                        succeeded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }));
        }

        while let Some(result) = handles.join_next().await {
            if let Err(e) = result {
                error!("Security evaluation worker task panicked: {}", e);
            }
        }

        let ok_count = succeeded.load(std::sync::atomic::Ordering::Relaxed);
        let err_count = failed.load(std::sync::atomic::Ordering::Relaxed);
        if ok_count > 0 || err_count > 0 {
            info!(
                "Bug security evaluation batch finished: {} succeeded, {} failed",
                ok_count, err_count
            );
        }
        (ok_count, err_count)
    }

    /// Evaluates a single canonical bug identified by public `<project>-<uuid>`
    /// (or numeric row ID) synchronously under a lease.
    pub async fn evaluate_single_bug_security(
        &self,
        bug_ref: &str,
    ) -> anyhow::Result<(crate::db::Bug, crate::security_eval::SecurityEvaluation)> {
        let trimmed = bug_ref.trim();
        let target = match self.db.get_bug_by_bugid(trimmed).await? {
            Some(b) => b,
            None => {
                if let Ok(num_id) = trimmed.parse::<i64>() {
                    self.db
                        .get_bug(num_id)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("bug {} not found", trimmed))?
                } else {
                    anyhow::bail!("bug {} not found", trimmed);
                }
            }
        };
        if target.pipeline_state != crate::db::BugPipelineState::Succeeded
            || target.duplicate_of_id.is_some()
        {
            anyhow::bail!(
                "bug {} is not a canonical verified bug (state: {}, duplicate_of_id: {:?})",
                target.bugid,
                target.pipeline_state,
                target.duplicate_of_id
            );
        }
        if !matches!(
            target.lifecycle_status,
            crate::db::BugLifecycleStatus::Open
                | crate::db::BugLifecycleStatus::Fixed
                | crate::db::BugLifecycleStatus::Closed
        ) {
            anyhow::bail!(
                "bug {} has lifecycle status '{}' and is not eligible for security evaluation",
                target.bugid,
                target.lifecycle_status
            );
        }

        let lease_ttl_seconds = clamp_lease_ttl_seconds(self.settings.lease_ttl_seconds);
        let claim_id = new_claim_id(&self.worker_id);
        let claim_started = tokio::time::Instant::now();
        let claimed = self
            .db
            .claim_specific_bug_for_security_eval(target.id, &claim_id, lease_ttl_seconds)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "bug {} is currently leased by another worker; try again once its active analysis completes",
                    target.bugid
                )
            })?;

        let repo_path = std::path::PathBuf::from(&self.repo_path);
        let eval = self
            .run_claimed_security_eval(
                &claimed,
                &claim_id,
                claim_started,
                lease_ttl_seconds,
                &repo_path,
                None,
                SecurityLeasePolicy::ReleaseImmediate,
            )
            .await
            .ok_or_else(|| {
                anyhow::anyhow!("security evaluation failed for bug {}", claimed.bugid)
            })?;

        let refreshed = self
            .db
            .get_bug_on_write_conn(claimed.id)
            .await?
            .unwrap_or(claimed);
        Ok((refreshed, eval))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_claimed_security_eval(
        &self,
        bug: &crate::db::Bug,
        claim_id: &str,
        claim_started: tokio::time::Instant,
        lease_ttl_seconds: i64,
        repo_path: &std::path::Path,
        cached_tm: Option<&crate::threat_model::KernelThreatModel>,
        lease_policy: SecurityLeasePolicy,
    ) -> Option<crate::security_eval::SecurityEvaluation> {
        let effective_project = crate::workflows::linux_bug::infer_project_from_bug_or_tool(
            Some(&bug.bugid),
            None,
            self.project,
        );
        let scoped_db = self.db.with_bug_claim(bug.id, claim_id).with_bug_actor(
            "sashiko",
            Self::security_eval_tool_name(effective_project),
            Some(self.provider.get_capabilities().model_name),
        );

        let eval_res = run_while_leased(
            crate::workflows::linux_bug::evaluate_bug_security_for_project_with_options(
                self.provider.as_ref(),
                repo_path,
                bug,
                effective_project,
                cached_tm,
                self.effort,
                self.max_interactions,
            ),
            maintain_lease(
                &scoped_db,
                bug.id,
                claim_id,
                lease_ttl_seconds,
                lease_deadline(claim_started, lease_ttl_seconds),
            ),
        )
        .await;

        let Some(eval_res) = eval_res else {
            warn!(
                "Cancelled security evaluation of bug {} after losing its lease",
                bug.bugid
            );
            return None;
        };

        match eval_res {
            Ok(session_result) => {
                let logs = serde_json::to_string(&session_result.history).ok();
                match scoped_db
                    .record_bug_security_evaluation(
                        bug.id,
                        crate::db::SecurityEvaluationRecordParams {
                            evaluation: &session_result.output,
                            logs: logs.as_deref(),
                            tokens_in: Some(session_result.usage.prompt_tokens),
                            tokens_out: Some(session_result.usage.completion_tokens),
                            tokens_cached: session_result.usage.cached_tokens,
                            release_lease: lease_policy.releases_on_finish(),
                        },
                    )
                    .await
                {
                    Ok(true) => {
                        info!(
                            "Evaluated security of bug {}: {} {:.1} ({})",
                            bug.bugid,
                            session_result.output.qualitative_rating,
                            session_result.output.score,
                            session_result.output.security_class
                        );
                        Some(session_result.output)
                    }
                    Ok(false) => {
                        warn!(
                            "Could not persist security evaluation for bug {} (lease or state changed)",
                            bug.bugid
                        );
                        None
                    }
                    Err(e) => {
                        warn!(
                            "Database error persisting security evaluation for bug {}: {}",
                            bug.bugid, e
                        );
                        if let Some(cooldown) = lease_policy.failure_cooldown_secs() {
                            let _ = scoped_db
                                .release_security_eval_lease(bug.id, cooldown)
                                .await;
                        }
                        None
                    }
                }
            }
            Err(e) => {
                warn!("Security evaluation failed for bug {}: {}", bug.bugid, e);
                if let Some(cooldown) = lease_policy.failure_cooldown_secs() {
                    let _ = scoped_db
                        .release_security_eval_lease(bug.id, cooldown)
                        .await;
                }
                None
            }
        }
    }

    pub async fn run(&self) {
        review_jobs::track(self.poll_bugs()).await;
    }

    async fn poll_bugs(&self) {
        let concurrency = self.settings.concurrency.max(1);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let lease_ttl_seconds = clamp_lease_ttl_seconds(self.settings.lease_ttl_seconds);
        let max_attempts = self.settings.max_attempts.max(1);
        let fix_check_enabled = self.settings.fix_check_enabled;
        let fix_check_interval = self.settings.fix_check_interval_seconds;
        let security_eval_enabled = self.settings.security_eval_enabled;
        let security_eval_interval = self.settings.security_eval_interval_seconds;
        let security_eval_batch_size = self.settings.security_eval_batch_size.max(1);

        info!(
            "Starting Bug Worker as {} (project {}, concurrency {}, lease {}s renewed every {}s, {} attempts max, fix check: {}/{}s, security eval: {}/{}s batch {})...",
            self.worker_id,
            self.project.as_str(),
            concurrency,
            lease_ttl_seconds,
            ((lease_ttl_seconds as u64) / 3).clamp(1, BUG_LEASE_RENEW_INTERVAL_SECONDS),
            max_attempts,
            fix_check_enabled,
            fix_check_interval,
            security_eval_enabled,
            security_eval_interval,
            security_eval_batch_size
        );
        if let Err(e) = self.db.recover_stale_running_bugs().await {
            error!(
                "Failed to requeue interrupted bug analyses on startup: {}",
                e
            );
        }
        let mut last_fix_check: Option<tokio::time::Instant> = None;
        let mut fix_check_handle: Option<tokio::task::JoinHandle<Option<()>>> = None;
        let mut last_security_eval: Option<tokio::time::Instant> = None;
        let mut security_eval_handle: Option<tokio::task::JoinHandle<Option<()>>> = None;

        loop {
            if fix_check_handle.as_ref().is_some_and(|h| h.is_finished())
                && let Some(handle) = fix_check_handle.take()
                && let Err(e) = handle.await
            {
                error!("Background upstream bug fix check task failed: {}", e);
            }

            if fix_check_enabled
                && fix_check_interval > 0
                && fix_check_handle.is_none()
                && last_fix_check
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(fix_check_interval))
            {
                last_fix_check = Some(tokio::time::Instant::now());
                let worker = self.clone();
                fix_check_handle = Some(review_jobs::spawn(async move {
                    worker.check_open_bugs_upstream().await;
                }));
            }

            if security_eval_handle
                .as_ref()
                .is_some_and(|h| h.is_finished())
                && let Some(handle) = security_eval_handle.take()
                && let Err(e) = handle.await
            {
                error!("Background bug security evaluation task failed: {}", e);
            }

            if security_eval_enabled
                && security_eval_interval > 0
                && security_eval_handle.is_none()
                && last_security_eval
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(security_eval_interval))
            {
                last_security_eval = Some(tokio::time::Instant::now());
                let worker = self.clone();
                security_eval_handle = Some(review_jobs::spawn(async move {
                    worker
                        .evaluate_bugs_security_batch(security_eval_batch_size, concurrency)
                        .await;
                }));
            }

            let Ok(Ok(permit)) =
                tokio::time::timeout(Duration::from_secs(5), semaphore.clone().acquire_owned())
                    .await
            else {
                continue;
            };

            let claim_id = new_claim_id(&self.worker_id);
            let claim_started = tokio::time::Instant::now();
            match self
                .db
                .claim_pending_bug(&claim_id, lease_ttl_seconds, max_attempts)
                .await
            {
                Ok(Some(bug)) => {
                    let worker = self.clone();
                    review_jobs::spawn(async move {
                        let _permit = permit;
                        let _ = worker
                            .process_claimed_bug(bug, &claim_id, claim_started, lease_ttl_seconds)
                            .await;
                    });
                }
                Ok(None) => {
                    drop(permit);
                    // Nothing left to claim, so this is the cheapest moment to
                    // retire the bugs that have run out of attempts.
                    if let Err(e) = self.db.abandon_exhausted_bugs(max_attempts).await {
                        error!("Failed to abandon exhausted bugs: {}", e);
                    }
                    sleep(Duration::from_secs(5)).await;
                }
                Err(e) => {
                    drop(permit);
                    error!("Database error while claiming a bug for analysis: {}", e);
                    sleep(Duration::from_secs(10)).await;
                }
            }
        }
    }

    /// Atomically inserts, claims, and synchronously processes a candidate bug
    /// in a single step so no concurrent `BugWorker` can claim the pending row
    /// between insertion and deduplication.
    pub async fn submit_and_process_bug(
        &self,
        attributed_db: &crate::db::Database,
        input: crate::api::BugInput,
    ) -> anyhow::Result<Option<crate::api::BugOutcome>> {
        let lease_ttl_seconds = clamp_lease_ttl_seconds(self.settings.lease_ttl_seconds);
        let claim_id = new_claim_id(&self.worker_id);
        let claim_started = tokio::time::Instant::now();
        let bug = crate::workflows::linux_bug::create_claimed_issue_for_project(
            self.provider.as_ref(),
            attributed_db,
            input,
            self.project,
            &claim_id,
            lease_ttl_seconds,
        )
        .await?;
        self.process_claimed_bug(bug, &claim_id, claim_started, lease_ttl_seconds)
            .await
    }

    async fn process_claimed_bug(
        &self,
        bug: crate::db::Bug,
        claim_id: &str,
        claim_started: tokio::time::Instant,
        lease_ttl_seconds: i64,
    ) -> anyhow::Result<Option<crate::api::BugOutcome>> {
        let effective_project = crate::workflows::linux_bug::infer_project_from_bug_or_tool(
            Some(&bug.bugid),
            None,
            self.project,
        );
        let bug_tool = match effective_project {
            crate::project::ProjectId::Linux => "sashiko:linux_bug",
            crate::project::ProjectId::Sashiko => "sashiko:sashiko_bug",
            crate::project::ProjectId::Gcc => "sashiko:gcc_bug",
            crate::project::ProjectId::Qemu => "sashiko:qemu_bug",
            crate::project::ProjectId::Zephyr => "sashiko:zephyr_bug",
            crate::project::ProjectId::E2fsprogs => "sashiko:e2fsprogs_bug",
            crate::project::ProjectId::Llvm => "sashiko:llvm_bug",
            crate::project::ProjectId::BinutilsGdb => "sashiko:binutils_gdb_bug",
            crate::project::ProjectId::Openjdk => "sashiko:openjdk_bug",
            crate::project::ProjectId::Cpython => "sashiko:cpython_bug",
        };
        let actor = if !bug.reporter.is_empty() {
            bug.reporter.as_str()
        } else {
            "sashiko"
        };
        let db = self.db.with_bug_claim(bug.id, claim_id).with_bug_actor(
            actor,
            bug_tool,
            Some(self.provider.get_capabilities().model_name),
        );
        debug!("Processing raw bug ID {} ({})", bug.id, bug.bugid);

        let input = if let Some(raw) = bug.raw_input() {
            serde_json::from_str::<BugInput>(&raw).ok()
        } else {
            None
        }
        .unwrap_or_else(|| BugInput {
            problem: bug.problem().to_string(),
            reasoning: bug
                .severity_explanation()
                .unwrap_or_else(|| "No reasoning provided.".to_string()),
            locations: bug.locations(),
            // The stored bug keeps the subsystem names but the
            // read model drops their provenance, so they are
            // rebuilt as caller supplied. Nothing is lost: the
            // analysis re-resolves subsystems from MAINTAINERS
            // before the outcome is written back.
            subsystems: bug
                .subsystems
                .iter()
                .map(|name| AttributedSubsystem::new(name, SubsystemSource::CallerSupplied))
                .collect(),
            source_files: bug.source_files().unwrap_or_default(),
            commit_sha: bug.discovered_in_commit.clone(),
            patchset_id: bug.discovered_in_patchset_id,
            patch_id: bug.discovered_in_patch_id,
            baseline_sha: bug.discovered_in_commit.clone(),
            review_id: None,
            min_severity: None,
        });

        let tools = Some(Arc::new(
            self.build_verification_toolbox(bug.discovered_in_commit.as_deref()),
        ));

        let effective_min_severity = self.min_severity.or(input.min_severity);
        let analysis = run_while_leased(
            crate::workflows::linux_bug::process_issue_worker_with_min_severity(
                self.provider.as_ref(),
                tools,
                &db,
                &bug,
                input,
                Some("bug_worker"),
                effective_project,
                effective_min_severity,
            ),
            maintain_lease(
                &db,
                bug.id,
                claim_id,
                lease_ttl_seconds,
                lease_deadline(claim_started, lease_ttl_seconds),
            ),
        )
        .await;
        let dedup_owner =
            crate::workflows::linux_bug::bug_dedup_lease_owner(bug.id, Some(claim_id));
        let _ = db.release_bug_dedup_lease(&dedup_owner).await;
        let Some(analysis) = analysis else {
            warn!(
                "Cancelled analysis of bug {} after losing its lease",
                bug.bugid
            );
            return Ok(None);
        };

        match analysis {
            Ok(mut outcome) => {
                info!("Successfully processed bug {}: {}", bug.bugid, outcome);
                if self.settings.security_eval_enabled
                    && let crate::api::BugOutcome::NewlyDiscovered {
                        bug: ref mut discovered_bug,
                    } = outcome
                {
                    let sec_started = tokio::time::Instant::now();
                    match db
                        .renew_bug_lease(discovered_bug.id, claim_id, lease_ttl_seconds)
                        .await
                    {
                        Ok(true) => {
                            let repo_path = std::path::PathBuf::from(&self.repo_path);
                            if self
                                .run_claimed_security_eval(
                                    discovered_bug,
                                    claim_id,
                                    sec_started,
                                    lease_ttl_seconds,
                                    &repo_path,
                                    None,
                                    SecurityLeasePolicy::KeepOuterLease,
                                )
                                .await
                                .is_some()
                                && let Ok(Some(refreshed)) =
                                    db.get_bug_on_write_conn(discovered_bug.id).await
                            {
                                *discovered_bug = refreshed;
                            }
                        }
                        Ok(false) => {
                            warn!(
                                "Skipping inline security evaluation for {}: lease expired before start; background sweep will evaluate it",
                                discovered_bug.bugid
                            );
                        }
                        Err(e) => {
                            warn!(
                                "Failed to renew lease before inline security evaluation of {}: {}",
                                discovered_bug.bugid, e
                            );
                        }
                    }
                }
                // The workflow records the outcome; this only
                // drops the claim so the row stops looking
                // like it is still being worked on.
                if let Err(e) = db.release_bug_lease(bug.id).await {
                    error!("Failed to release lease on bug {}: {}", bug.bugid, e);
                }
                Ok(Some(outcome))
            }
            Err(e) => {
                error!("Failed to process bug {}: {}", bug.bugid, e);
                let error_msg = format!("Error during async processing: {}", e);
                if let Err(db_err) = db.fail_bug_analysis(bug.id, &error_msg).await {
                    warn!(
                        "Could not settle failed analysis of bug {}: {}",
                        bug.bugid, db_err
                    );
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn losing_a_lease_drops_the_analysis() {
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Dropped(dropped.clone());
        let result = run_while_leased(
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            },
            async {},
        )
        .await;
        assert!(result.is_none());
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn completion_and_unwinding_drop_renewal() {
        for panic in [false, true] {
            let dropped = Arc::new(AtomicBool::new(false));
            let guard = Dropped(dropped.clone());
            let result = std::panic::AssertUnwindSafe(run_while_leased(
                async {
                    assert!(!panic, "analysis unwound");
                    42
                },
                async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                },
            ));
            let result = futures_util::FutureExt::catch_unwind(result).await;
            if panic {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), Some(42));
            }
            assert!(dropped.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn renewal_stops_at_the_last_confirmed_deadline() {
        let db = Database::new(&crate::settings::DatabaseSettings {
            url: ":memory:".into(),
            token: String::new(),
        })
        .await
        .unwrap();
        // No schema is needed: expiry must stop the renewal before its next
        // database request, rather than waiting another renewal interval.
        tokio::time::timeout(
            Duration::from_secs(1),
            maintain_lease(
                &db,
                1,
                "owner",
                BUG_LEASE_TTL_SECONDS,
                tokio::time::Instant::now(),
            ),
        )
        .await
        .unwrap();
    }

    #[test]
    fn attempts_from_one_process_have_distinct_claim_ids() {
        let first = new_claim_id("host:123");
        let second = new_claim_id("host:123");
        assert!(first.starts_with("host:123:"));
        assert_ne!(first, second);
    }

    struct DummyProvider;

    #[async_trait::async_trait]
    impl AiProvider for DummyProvider {
        async fn generate_content(
            &self,
            _req: crate::ai::AiRequest,
        ) -> anyhow::Result<crate::ai::AiResponse> {
            anyhow::bail!("DummyProvider should not be called on zero-candidate advance")
        }

        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "dummy".to_string(),
                context_window_size: 8192,
            }
        }
    }

    #[tokio::test]
    async fn check_open_bugs_upstream_advances_bug_with_active_lease() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();

        let run_git = |args: &[&str]| {
            let out = crate::git_cmd::in_dir(repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&["init", "-b", "master"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        std::fs::write(repo.join("foo.c"), "int foo(void) { return 0; }\n").unwrap();
        run_git(&["add", "foo.c"]);
        run_git(&["commit", "-m", "initial"]);
        let sha1 = run_git(&["rev-parse", "HEAD"]);

        std::fs::write(repo.join("bar.c"), "int bar(void) { return 1; }\n").unwrap();
        run_git(&["add", "bar.c"]);
        run_git(&["commit", "-m", "unrelated change"]);
        let sha2 = run_git(&["rev-parse", "HEAD"]);

        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();

        let id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-worker-test".to_string(),
                title: "bug in foo".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 1000,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: Some(sha1.clone()),
                source_ref: Some(sha1.clone()),
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![],
            })
            .await
            .unwrap();
        db.update_bug_outcome(
            id,
            crate::db::UpdateBugOutcomeParams {
                lifecycle_status: crate::db::BugLifecycleStatus::Open,
                problem: Some("bug in foo"),
                source_files: Some(&["foo.c".to_string()]),
                severity: crate::db::Severity::Medium,
                inline_review: "report",
                verified_on_sha: Some(&sha1),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let disabled_worker = BugWorker::new(
            db.clone(),
            Arc::new(DummyProvider),
            repo.to_string_lossy().to_string(),
        )
        .with_settings(crate::settings::LinuxBugSettings {
            enabled: true,
            fix_check_enabled: false,
            lease_ttl_seconds: 60,
            max_attempts: 3,
            fix_check_interval_seconds: 60,
            fix_check_batch_size: 10,
            ..Default::default()
        });
        assert_eq!(disabled_worker.check_open_bugs_upstream().await, 0);

        let worker = BugWorker::new(
            db.clone(),
            Arc::new(DummyProvider),
            repo.to_string_lossy().to_string(),
        )
        .with_settings(crate::settings::LinuxBugSettings {
            enabled: true,
            fix_check_enabled: true,
            lease_ttl_seconds: 60,
            max_attempts: 3,
            fix_check_interval_seconds: 60,
            fix_check_batch_size: 10,
            ..Default::default()
        });

        let checked = worker.check_open_bugs_upstream().await;
        assert_eq!(checked, 1);

        let updated = db.get_bug(id).await.unwrap().unwrap();
        assert_eq!(updated.verified_on_sha().as_deref(), Some(sha2.as_str()));
        assert!(!updated.is_fixed());
    }

    struct CountingStillPresentProvider {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AiProvider for CountingStillPresentProvider {
        async fn generate_content(
            &self,
            _req: crate::ai::AiRequest,
        ) -> anyhow::Result<crate::ai::AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(crate::ai::AiResponse {
                content: Some(
                    r#"{"status":"still_present","fixing_commit_sha":null,"explanation":"Defect remains present after unrelated refactor."}"#
                        .to_string(),
                ),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "counting-mock".to_string(),
                context_window_size: 8192,
            }
        }
    }

    #[tokio::test]
    async fn check_open_bugs_upstream_advances_all_untouched_while_capping_llm_batch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();

        let run_git = |args: &[&str]| {
            let out = crate::git_cmd::in_dir(repo).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&["init", "-b", "master"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        for i in 0..8 {
            std::fs::write(repo.join(format!("untouched_{i}.c")), "int x = 0;\n").unwrap();
        }
        for i in 0..4 {
            std::fs::write(repo.join(format!("touched_{i}.c")), "int y = 0;\n").unwrap();
        }
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);
        let sha1 = run_git(&["rev-parse", "HEAD"]);

        for i in 0..4 {
            std::fs::write(repo.join(format!("touched_{i}.c")), "int y = 1;\n").unwrap();
        }
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "modify touched files"]);
        let sha2 = run_git(&["rev-parse", "HEAD"]);

        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();

        let mut untouched_ids = Vec::new();
        for i in 0..8 {
            let file = format!("untouched_{i}.c");
            let id = db
                .create_bug(&crate::db::NewBug {
                    bugid: format!("linux-untouched-{i}"),
                    title: format!("bug in {file}"),
                    lifecycle_status: crate::db::BugLifecycleStatus::New,
                    pipeline_state: crate::db::BugPipelineState::Pending,
                    assignee: None,
                    reporter: "sashiko".to_string(),
                    reported_at: 1000 + i,
                    discovered_in_patchset_id: None,
                    discovered_in_patch_id: None,
                    discovered_in_commit: Some(sha1.clone()),
                    source_ref: Some(sha1.clone()),
                    vector_json: None,
                    duplicate_of_id: None,
                    subsystems: vec![],
                })
                .await
                .unwrap();
            db.update_bug_outcome(
                id,
                crate::db::UpdateBugOutcomeParams {
                    lifecycle_status: crate::db::BugLifecycleStatus::Open,
                    problem: Some("bug"),
                    source_files: Some(std::slice::from_ref(&file)),
                    severity: crate::db::Severity::Medium,
                    inline_review: "report",
                    verified_on_sha: Some(&sha1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            untouched_ids.push(id);
        }

        let mut touched_ids = Vec::new();
        for i in 0..4 {
            let file = format!("touched_{i}.c");
            let id = db
                .create_bug(&crate::db::NewBug {
                    bugid: format!("linux-touched-{i}"),
                    title: format!("bug in {file}"),
                    lifecycle_status: crate::db::BugLifecycleStatus::New,
                    pipeline_state: crate::db::BugPipelineState::Pending,
                    assignee: None,
                    reporter: "sashiko".to_string(),
                    reported_at: 2000 + i,
                    discovered_in_patchset_id: None,
                    discovered_in_patch_id: None,
                    discovered_in_commit: Some(sha1.clone()),
                    source_ref: Some(sha1.clone()),
                    vector_json: None,
                    duplicate_of_id: None,
                    subsystems: vec![],
                })
                .await
                .unwrap();
            db.update_bug_outcome(
                id,
                crate::db::UpdateBugOutcomeParams {
                    lifecycle_status: crate::db::BugLifecycleStatus::Open,
                    problem: Some("bug"),
                    source_files: Some(std::slice::from_ref(&file)),
                    severity: crate::db::Severity::Medium,
                    inline_review: "report",
                    verified_on_sha: Some(&sha1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            touched_ids.push(id);
        }

        let provider = Arc::new(CountingStillPresentProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let worker = BugWorker::new(
            db.clone(),
            provider.clone(),
            repo.to_string_lossy().to_string(),
        )
        .with_settings(crate::settings::LinuxBugSettings {
            enabled: true,
            fix_check_enabled: true,
            lease_ttl_seconds: 60,
            max_attempts: 3,
            fix_check_interval_seconds: 60,
            fix_check_batch_size: 2,
            ..Default::default()
        });

        // Sweep 1: all 8 untouched bugs advance without LLM, plus 2 of the 4
        // touched bugs are evaluated via the LLM (capped by fix_check_batch_size = 2).
        let checked_first = worker.check_open_bugs_upstream().await;
        assert_eq!(checked_first, 10);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

        for id in &untouched_ids {
            let b = db.get_bug(*id).await.unwrap().unwrap();
            assert_eq!(b.verified_on_sha().as_deref(), Some(sha2.as_str()));
        }

        // Sweep 2: the remaining 2 touched bugs are evaluated via the LLM.
        let checked_second = worker.check_open_bugs_upstream().await;
        assert_eq!(checked_second, 2);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 4);

        for id in &touched_ids {
            let b = db.get_bug(*id).await.unwrap().unwrap();
            assert_eq!(b.verified_on_sha().as_deref(), Some(sha2.as_str()));
        }
    }

    #[derive(Default)]
    struct GatedProvider {
        active: std::sync::atomic::AtomicUsize,
        max_active: std::sync::atomic::AtomicUsize,
        two_active_notify: tokio::sync::Notify,
        release_gate: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl AiProvider for GatedProvider {
        async fn generate_content(
            &self,
            _req: crate::ai::AiRequest,
        ) -> anyhow::Result<crate::ai::AiResponse> {
            struct ActiveCall<'a>(&'a std::sync::atomic::AtomicUsize);
            impl Drop for ActiveCall<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }

            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            let _active = ActiveCall(&self.active);
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            if cur >= 2 {
                self.two_active_notify.notify_one();
            }
            self.release_gate.notified().await;
            anyhow::bail!("simulated provider failure after gate release")
        }

        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "gated-mock".to_string(),
                context_window_size: 8192,
            }
        }
    }

    #[tokio::test]
    async fn bug_worker_run_bounds_concurrent_claims_and_analyses() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();

        let mut bug_ids = Vec::new();
        for i in 0..5 {
            let id = db
                .create_bug(&crate::db::NewBug {
                    bugid: format!("linux-bounded-{i}"),
                    title: format!("pending bug {i}"),
                    lifecycle_status: crate::db::BugLifecycleStatus::New,
                    pipeline_state: crate::db::BugPipelineState::Pending,
                    assignee: None,
                    reporter: "sashiko".to_string(),
                    reported_at: 1000 + i,
                    discovered_in_patchset_id: None,
                    discovered_in_patch_id: None,
                    discovered_in_commit: None,
                    source_ref: None,
                    vector_json: None,
                    duplicate_of_id: None,
                    subsystems: vec![],
                })
                .await
                .unwrap();
            bug_ids.push(id);
        }

        let provider = Arc::new(GatedProvider::default());
        let two_active = provider.two_active_notify.notified();

        let worker = BugWorker::new(
            db.clone(),
            provider.clone(),
            dir.path().to_string_lossy().to_string(),
        )
        .with_settings(crate::settings::LinuxBugSettings {
            enabled: true,
            concurrency: 2,
            fix_check_enabled: false,
            lease_ttl_seconds: 60,
            max_attempts: 1,
            fix_check_interval_seconds: 0,
            fix_check_batch_size: 10,
            ..Default::default()
        });

        let handle = tokio::spawn(async move {
            worker.run().await;
        });

        tokio::time::timeout(Duration::from_secs(5), two_active)
            .await
            .expect("two worker tasks should reach generate_content");

        // Give the worker loop a moment to attempt any additional claims; because
        // both semaphore permits are held, the remaining 3 bugs must stay Pending.
        sleep(Duration::from_millis(50)).await;

        assert_eq!(provider.active.load(Ordering::SeqCst), 2);
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 2);

        let mut running_count = 0;
        let mut pending_count = 0;
        for id in &bug_ids {
            let b = db.get_bug(*id).await.unwrap().unwrap();
            match b.pipeline_state {
                crate::db::BugPipelineState::Running => running_count += 1,
                crate::db::BugPipelineState::Pending => pending_count += 1,
                other => panic!("unexpected pipeline_state while gated: {other:?}"),
            }
        }
        assert_eq!(
            running_count, 2,
            "only 2 bugs should be claimed while gated"
        );
        assert_eq!(pending_count, 3, "remaining 3 bugs must remain Pending");

        handle.abort();
        provider.release_gate.notify_waiters();
    }

    #[tokio::test]
    async fn dropping_batch_stops_calls_without_failure_cooldown() -> anyhow::Result<()> {
        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await?,
        );
        db.migrate().await?;
        for i in 0..2 {
            db.create_bug(&serde_json::from_value(serde_json::json!({
                "bugid": format!("linux-cancel-{i}"),
                "title": format!("Pending evaluation {i}"),
                "lifecycle_status": "open",
                "pipeline_state": "succeeded",
            }))?)
            .await?;
        }

        let provider = Arc::new(GatedProvider::default());
        let worker = BugWorker::new(db.clone(), provider.clone(), String::new());
        let stop = tokio::sync::watch::Sender::new(false);
        let mut batch = Box::pin(
            review_jobs::TEST_STOP.scope(stop.clone(), worker.evaluate_bugs_security_batch(2, 2)),
        );
        let active = provider.two_active_notify.notified();
        tokio::select! {
            result = &mut batch => panic!("batch finished before interrupt: {result:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), active) => started?,
        }
        assert_eq!(stop.receiver_count(), 2);
        drop(batch);
        // Dropping the JoinSet alone must stop both workers, without a
        // process shutdown signal or a failure from the provider.
        tokio::time::timeout(Duration::from_secs(2), stop.closed()).await?;
        assert_eq!(provider.active.load(Ordering::SeqCst), 0);

        // A failure cooldown clears locked_by. Interrupted claims instead
        // retain their original owner until the normal lease expires.
        let mut rows = db
            .conn
            .query(
                "SELECT COUNT(*) FROM bugs
                 WHERE locked_by IS NOT NULL AND lease_expires_at IS NOT NULL",
                (),
            )
            .await?;
        assert_eq!(rows.next().await?.unwrap().get::<i64>(0)?, 2);
        Ok(())
    }

    struct FailOnceThenRecordEffortProvider {
        calls: std::sync::atomic::AtomicUsize,
        observed_efforts: std::sync::Mutex<Vec<Option<crate::ai::ReasoningEffort>>>,
    }

    #[async_trait::async_trait]
    impl AiProvider for FailOnceThenRecordEffortProvider {
        async fn generate_content(
            &self,
            req: crate::ai::AiRequest,
        ) -> anyhow::Result<crate::ai::AiResponse> {
            self.observed_efforts
                .lock()
                .unwrap()
                .push(req.reasoning_effort);
            let call_num = self.calls.fetch_add(1, Ordering::SeqCst);
            if call_num == 0 {
                anyhow::bail!("transient provider error");
            }
            Ok(crate::ai::AiResponse {
                content: Some(
                    serde_json::json!({
                        "security_class": "not_security",
                        "trust_boundary": null,
                        "attacker_model": null,
                        "summary": "Pure build fix with zero runtime security impact.",
                        "cvss_v4": null,
                        "metric_justifications": null
                    })
                    .to_string(),
                ),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "gemini-4-argon".to_string(),
                context_window_size: 8192,
            }
        }
    }

    #[tokio::test]
    async fn single_bug_security_eval_rejects_dismissed_allows_retry_and_forwards_effort() {
        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();

        let dismissed_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-sec-dismissed".to_string(),
                title: "dismissed bug".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::Dismissed,
                pipeline_state: crate::db::BugPipelineState::Succeeded,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 1000,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![],
            })
            .await
            .unwrap();
        assert!(dismissed_id > 0);

        let open_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-sec-open".to_string(),
                title: "open bug".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::Open,
                pipeline_state: crate::db::BugPipelineState::Succeeded,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 1001,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![],
            })
            .await
            .unwrap();
        assert!(open_id > 0);

        let provider = Arc::new(FailOnceThenRecordEffortProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            observed_efforts: std::sync::Mutex::new(Vec::new()),
        });
        let default_worker = BugWorker::new(db.clone(), provider.clone(), String::new());
        assert_eq!(
            default_worker.max_interactions,
            crate::workflows::linux_bug::DEFAULT_SECURITY_EVAL_MAX_TURNS
        );
        let worker = default_worker
            .with_effort(Some(crate::ai::EffortMode::High))
            .with_max_interactions(100);

        let dismissed_err = worker
            .evaluate_single_bug_security("linux-sec-dismissed")
            .await
            .expect_err("dismissed bug must be rejected");
        assert!(
            dismissed_err
                .to_string()
                .contains("has lifecycle status 'dismissed'"),
            "unexpected error: {dismissed_err}"
        );

        let first_err = worker
            .evaluate_single_bug_security("linux-sec-open")
            .await
            .expect_err("first attempt fails transiently");
        assert!(
            first_err.to_string().contains("security evaluation failed"),
            "unexpected error: {first_err}"
        );

        // Immediate retry must succeed without hitting a false active-lease error.
        let (updated, eval) = worker
            .evaluate_single_bug_security("linux-sec-open")
            .await
            .expect("immediate retry should succeed");
        assert_eq!(updated.security_score_tenths(), Some(0));
        assert_eq!(
            eval.security_class,
            crate::security_eval::SecurityClass::NotSecurity
        );

        let efforts = provider.observed_efforts.lock().unwrap().clone();
        assert_eq!(
            efforts,
            vec![
                Some(crate::ai::ReasoningEffort::High),
                Some(crate::ai::ReasoningEffort::High),
            ]
        );
    }
}
