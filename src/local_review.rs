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

use crate::{
    git_ops::{
        GitWorktree, extract_patch_metadata, get_commit_hash, resolve_git_range,
        split_merge_cover_letter,
    },
    settings::{AiSettings, Settings},
    toolbox::ToolBox,
    worker::{
        PatchInput, ReviewInput, Worker, WorkerConfig, calculate_series_range,
        prompts::PromptRegistry,
    },
};
use anyhow::{Context, Result, anyhow};
use futures_util::stream::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;
use tracing::{debug, error, info};

/// What a worker is asked to do: only what the settings have no notion of, such
/// as which patch, which baseline, and where the prompts are.
///
/// Anything a settings file can also say — the provider, the stage list, whether
/// to skip the AI, the repository, the worktree directory — is not here. `main`
/// merges those onto the settings it read, so there is one answer to read.
#[derive(Clone, Debug)]
pub struct WorkerOptions {
    pub project: crate::project::ProjectId,
    pub baseline: Option<String>,
    pub prompts: PathBuf,
    pub review_patch_index: Option<i64>,
    pub review_commit: Option<String>,
    pub reuse_worktree: Option<PathBuf>,
    pub custom_prompt: Option<String>,
    pub current_tree: bool,
    /// Whether this local review is exactly `sashiko review HEAD` (a single
    /// commit at the checked-out tip). local_exec is only offered here, never
    /// for a range or a named branch.
    pub reviewing_head: bool,
    pub agent: bool,
    pub report_preexisting: bool,
    pub related_preexisting: crate::related_preexisting::RelatedPreexistingMode,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            project: crate::project::ProjectId::Linux,
            baseline: None,
            prompts: PathBuf::from("projects/linux/prompts"),
            review_patch_index: None,
            review_commit: None,
            reuse_worktree: None,
            custom_prompt: None,
            current_tree: false,
            reviewing_head: false,
            agent: false,
            report_preexisting: false,
            related_preexisting: Default::default(),
        }
    }
}

#[derive(Clone, Debug)]
/// What a local review is asked to do. The settings it works from arrive
/// separately, already read by the process that starts it.
pub struct ReviewOptions {
    pub project: crate::project::ProjectId,
    pub baseline: Option<String>,
    pub prompts: PathBuf,
    pub custom_prompt: Option<String>,
    pub agent: bool,
    pub report_preexisting: bool,
    pub related_preexisting: crate::related_preexisting::RelatedPreexistingMode,
}

impl Default for ReviewOptions {
    fn default() -> Self {
        Self {
            project: crate::project::ProjectId::Linux,
            baseline: None,
            prompts: PathBuf::from("projects/linux/prompts"),
            custom_prompt: None,
            agent: false,
            report_preexisting: false,
            related_preexisting: Default::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProgressEvent {
    ResolvingInput {
        input: String,
    },
    ResolvedCommits {
        commits: Vec<CommitSummary>,
    },
    BaselineResolved {
        rev: String,
        sha: String,
    },
    CurrentTreeReady {
        path: PathBuf,
    },
    WorktreeCreated {
        path: PathBuf,
    },
    ApplyingPatch {
        index: i64,
        total: usize,
        subject: String,
    },
    PatchApplied {
        index: i64,
    },
    PatchFailed {
        index: i64,
        error: String,
    },
    AiReviewStarted {
        patches: usize,
    },
    AiReviewPreScreenStarted {
        patch_index: i64,
    },
    AiReviewPlanningStarted {
        patch_index: i64,
    },
    AiReviewPlanReady {
        patch_index: i64,
        planned_stages: Vec<String>,
    },
    AiReviewStageStarted {
        patch_index: i64,
        stage: String,
    },
    AiReviewStageTurn {
        patch_index: i64,
        stage: String,
        turn: usize,
        max_turns: usize,
    },
    AiReviewStageFinished {
        patch_index: i64,
        stage: String,
    },
    AiReviewAttempt {
        patch_index: i64,
        attempt: usize,
        max_attempts: usize,
    },
    AiReviewFinished {
        patch_index: i64,
    },
    AiReviewFailed {
        patch_index: i64,
    },
    DesignReviewQueued {
        subject: String,
    },
    DesignReviewStageStarted {
        stage: String,
    },
    DesignReviewStageTurn {
        stage: String,
        turn: usize,
        max_turns: usize,
    },
    DesignReviewStageFinished {
        stage: String,
    },
    DesignReviewAttempt {
        attempt: usize,
        max_attempts: usize,
    },
    DesignReviewFinished,
    DesignReviewFailed,
    ReviewComplete {
        partial: bool,
    },
}

#[derive(Debug, Clone)]
pub struct CommitSummary {
    pub index: i64,
    pub sha: String,
    pub subject: String,
    pub author: String,
}

pub type ProgressCallback<'a> = dyn Fn(ProgressEvent) + Send + Sync + 'a;

/// Build the review input for a commit or commit range, together with every
/// commit the input resolved to, including any that carry the cover letter
/// rather than a change. The review's baseline is the parent of the first.
pub async fn build_review_input_from_git(
    repo_path: &Path,
    input: &str,
    progress: Option<&ProgressCallback<'_>>,
) -> Result<(ReviewInput, Vec<String>)> {
    emit(
        progress,
        ProgressEvent::ResolvingInput {
            input: input.to_string(),
        },
    );

    let shas = if input.contains("..") {
        resolve_git_range(repo_path, input).await?
    } else {
        vec![get_commit_hash(repo_path, input).await?]
    };
    // A range that ends in a series merge carries the series' cover letter in
    // the merge's message, and the merge is then not reviewed as a patch. A
    // b4 cover commit, which carries it too, is taken out below.
    let series = split_merge_cover_letter(repo_path, &shas).await;

    let mut extracted = Vec::with_capacity(series.shas.len());
    for sha in &series.shas {
        let meta = extract_patch_metadata(repo_path, sha)
            .await
            .with_context(|| format!("Failed to extract metadata for commit {}", sha))?;
        extracted.push((sha.clone(), meta));
    }

    let has_non_tracker = extracted.iter().any(|(_, m)| {
        crate::patch::parse_b4_submit_tracking(&m.subject, &m.message, &m.diff).is_none()
    });

    let mut patches = Vec::new();
    let mut summaries = Vec::new();
    let mut tracker_subject: Option<String> = None;
    let mut tracker_cover_letter: Option<String> = None;

    for (sha, meta) in extracted {
        if has_non_tracker
            && let Some(tracker) =
                crate::patch::parse_b4_submit_tracking(&meta.subject, &meta.message, &meta.diff)
        {
            if let Some(subj) = tracker.edited_subject {
                tracker_subject = Some(subj);
            }
            if tracker.cover_letter.is_some() {
                tracker_cover_letter = tracker.cover_letter;
            }
            continue;
        }

        let index = (patches.len() + 1) as i64;
        summaries.push(CommitSummary {
            index,
            sha: short_sha(&sha),
            subject: meta.subject.clone(),
            author: meta.author.clone(),
        });
        patches.push(PatchInput {
            index,
            diff: meta.diff,
            subject: Some(meta.subject),
            author: Some(meta.author),
            date: Some(meta.timestamp),
            message_id: None,
            commit_id: Some(sha),
            prior_version_context: None,
        });
    }

    // A merge's message wins if a range has both.
    let cover_letter = series.cover_letter.or(tracker_cover_letter);
    let subject = tracker_subject
        .or_else(|| patches.first().and_then(|p| p.subject.clone()))
        .unwrap_or_else(|| input.to_string());

    emit(
        progress,
        ProgressEvent::ResolvedCommits { commits: summaries },
    );

    Ok((
        ReviewInput {
            id: 0,
            subject,
            patches,
            known_disclosures: Vec::new(),
            candidate_bugs: Vec::new(),
            cover_letter,
        },
        shas,
    ))
}

pub async fn run_git_review(
    repo_path: PathBuf,
    input: String,
    options: ReviewOptions,
    settings: &Settings,
    progress: Option<&ProgressCallback<'_>>,
) -> Result<Value> {
    let (review_input, shas) = build_review_input_from_git(&repo_path, &input, progress).await?;
    let baseline = options
        .baseline
        .clone()
        .or_else(|| shas.first().map(|sha| format!("{}^", sha)));

    run_worker(
        review_input,
        WorkerOptions {
            project: options.project,
            baseline,
            prompts: options.prompts,
            custom_prompt: options.custom_prompt,
            current_tree: true,
            reviewing_head: input.trim() == "HEAD",
            agent: options.agent,
            report_preexisting: options.report_preexisting,
            related_preexisting: options.related_preexisting,
            ..WorkerOptions::default()
        },
        settings,
        progress,
    )
    .await
}

pub async fn run_worker(
    input: ReviewInput,
    options: WorkerOptions,
    settings: &Settings,
    progress: Option<&ProgressCallback<'_>>,
) -> Result<Value> {
    // Handed in, because the process read them once already: nothing here opens
    // the settings file, and nothing here merges an override onto it.
    let concurrency = settings.review.concurrency;
    let timeout_seconds = settings.review.timeout_seconds;
    let worktree_dir = settings.review.worktree_dir.as_deref().map(Path::new);

    let patchset_id = input.id;
    let subject = input.subject;
    let patches = input.patches;
    let known_disclosures = input.known_disclosures;
    let candidate_bugs = input.candidate_bugs;
    let cover_letter = input.cover_letter;
    let baseline_arg = if options.current_tree {
        options.baseline.clone().unwrap_or_default()
    } else {
        options
            .baseline
            .clone()
            .unwrap_or_else(|| "HEAD".to_string())
    };
    // The tree to review, which `main` resolved: a local review writes the
    // checkout it was run in, a worker given --repo writes that, and a daemon's
    // worker takes what the settings file says.
    let repo_path = Some(settings.git.repository_path.as_str())
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("Missing repository path"))?;

    let (worktree, baseline_sha) = if options.current_tree {
        emit(
            progress,
            ProgressEvent::CurrentTreeReady {
                path: repo_path.clone(),
            },
        );
        (
            GitWorktree::from_path(repo_path.clone(), repo_path.clone()),
            baseline_arg.clone(),
        )
    } else if let Some(path) = &options.reuse_worktree {
        let baseline_sha = get_commit_hash(&repo_path, &baseline_arg).await?;
        emit(
            progress,
            ProgressEvent::BaselineResolved {
                rev: baseline_arg.clone(),
                sha: short_sha(&baseline_sha),
            },
        );
        debug!("Reusing existing worktree at {:?}", path);
        (
            GitWorktree::from_path(path.clone(), repo_path.clone()),
            baseline_sha,
        )
    } else {
        let baseline_sha = get_commit_hash(&repo_path, &baseline_arg).await?;
        emit(
            progress,
            ProgressEvent::BaselineResolved {
                rev: baseline_arg.clone(),
                sha: short_sha(&baseline_sha),
            },
        );
        let worktree =
            GitWorktree::new_no_checkout(&repo_path, &baseline_sha, worktree_dir).await?;
        emit(
            progress,
            ProgressEvent::WorktreeCreated {
                path: worktree.path.clone(),
            },
        );
        (worktree, baseline_sha)
    };

    let result = run_worker_in_worktree(
        &worktree,
        settings,
        concurrency,
        timeout_seconds,
        patchset_id,
        subject,
        patches,
        &known_disclosures,
        &candidate_bugs,
        &baseline_arg,
        &baseline_sha,
        &options,
        cover_letter.as_deref(),
        progress,
    )
    .await;

    if !options.current_tree
        && let Err(e) = worktree.remove().await
    {
        error!("Failed to remove worktree: {}", e);
    }
    emit(
        progress,
        ProgressEvent::ReviewComplete {
            partial: result.as_ref().map_or(true, result_is_incomplete),
        },
    );

    result
}

#[allow(clippy::too_many_arguments)]
/// Wrap the raw provider with the decorators a worker-run review needs.
///
/// Per-turn logging is implemented once, as a provider decorator, rather than
/// in each front end: both local-CLI and daemon-spawned worker reviews run this
/// same path, so wrapping here covers both.
///
/// The limiters are skipped for a daemon-spawned worker, which reaches the
/// model through a stdio provider and is throttled by the daemon instead.
pub(crate) fn decorate_provider(
    inner: std::sync::Arc<dyn crate::ai::AiProvider>,
    ai: &AiSettings,
    llm_semaphore: &Arc<Semaphore>,
    quota: &Arc<crate::ai::quota::QuotaManager>,
    retry_budget: &Option<Arc<dyn crate::ai::backoff_provider::RetryBudget>>,
) -> std::sync::Arc<dyn crate::ai::AiProvider> {
    if ai.provider.starts_with("stdio-") {
        if ai.log_turns {
            return std::sync::Arc::new(crate::ai::logging_provider::LoggingProvider::new(inner));
        }
        return inner;
    }

    // Wrap concurrency and backoff decorators inside any outer response cache,
    // so cache hits do not acquire concurrency permits or consume rate-limit quota.
    let llm_semaphore = llm_semaphore.clone();
    let quota = quota.clone();
    let retry_budget = retry_budget.clone();
    let provider = crate::ai::decorate_uncached(inner, move |p| {
        let limited: std::sync::Arc<dyn crate::ai::AiProvider> = std::sync::Arc::new(
            crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider::new(
                p,
                llm_semaphore.clone(),
            )
            .with_budget(retry_budget.clone())
            .with_quota(Some(quota.clone())),
        );
        std::sync::Arc::new(crate::ai::backoff_provider::BackoffProvider::new(
            limited,
            quota.clone(),
            retry_budget.clone(),
        ))
    });

    if ai.log_turns {
        std::sync::Arc::new(crate::ai::logging_provider::LoggingProvider::new(provider))
    } else {
        provider
    }
}

/// Daemon-spawned workers (`stdio-*`) already have their retry lifecycle managed
/// by the parent `Reviewer` via `review.max_retries`, so retrying the full
/// workflow inside the child process as well would multiply attempts.
fn worker_max_attempts(ai: &AiSettings) -> usize {
    if ai.provider.starts_with("stdio-") {
        1
    } else {
        3
    }
}

/// Validates and extracts the inline review body from a worker result.
///
/// When findings are present without a non-empty `review_inline` string, this
/// returns an error so `review_single_patch` records `last_error` and fails the
/// attempt (allowing either the next in-process attempt or the parent daemon's
/// retry loop to run) instead of falling through and returning a successful
/// payload with a missing inline review.
fn extract_inline_review(patch_index: i64, output: Option<&Value>) -> Result<Option<String>> {
    let inline_content = output
        .and_then(|out| out.get("review_inline"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);

    let has_findings = output
        .and_then(|out| out.get("findings"))
        .and_then(|f| f.as_array())
        .is_some_and(|findings| !findings.is_empty());

    let has_related_preexisting = output
        .and_then(|out| out.get("related_preexisting"))
        .and_then(|f| f.as_array())
        .is_some_and(|items| !items.is_empty());

    if (has_findings || has_related_preexisting) && inline_content.is_none() {
        return Err(anyhow!(
            "Review failure on patch {}: Findings detected but review_inline field was missing or empty.",
            patch_index
        ));
    }

    Ok(inline_content)
}

fn is_safe_git_rev(rev: &str) -> bool {
    let trimmed = rev.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && !trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// Whether this review may offer `local_exec`: the operator opted in, the
/// review runs against their own checkout, it reviews a single HEAD commit,
/// and there is at least one non-empty allowlisted command.
fn local_exec_enabled(
    local_exec: bool,
    commands: &[String],
    current_tree: bool,
    reviewing_head: bool,
) -> bool {
    local_exec && current_tree && reviewing_head && commands.iter().any(|c| !c.trim().is_empty())
}

#[allow(clippy::too_many_arguments)]
async fn review_single_patch(
    worktree: &GitWorktree,
    settings: &Settings,
    patchset_id: i64,
    subject: &str,
    p: &PatchInput,
    all_patches: &[PatchInput],
    rich_patches: &[Value],
    known_disclosures: &[crate::related_preexisting::BugKey],
    candidate_bugs: &[Value],
    patch_shas: &HashMap<i64, String>,
    options: &WorkerOptions,
    cover_letter: Option<&str>,
    baseline_sha: &str,
    llm_semaphore: &Arc<Semaphore>,
    quota: &Arc<crate::ai::quota::QuotaManager>,
    spec_corpus: Option<&Arc<crate::toolbox::spec_tools::IndexedSpecCorpus>>,
    timeout_seconds: u64,
    local_exec_budget: &Arc<std::sync::atomic::AtomicUsize>,
    run_provider: Option<&Arc<dyn crate::ai::AiProvider>>,
    progress: Option<&ProgressCallback<'_>>,
) -> Result<Value> {
    // The AI section and the stage list as this process resolved them, command
    // line included.
    let ai = &settings.ai;
    let stages = settings.review.stages.clone();
    let retry_budget: Option<Arc<dyn crate::ai::backoff_provider::RetryBudget>> =
        (timeout_seconds > 0).then(|| {
            let deadline = Arc::new(std::sync::Mutex::new(
                tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_seconds),
            ));
            Arc::new(crate::ai::backoff_provider::DeadlineBudget::new(deadline))
                as Arc<dyn crate::ai::backoff_provider::RetryBudget>
        });
    let max_attempts = worker_max_attempts(ai);
    let mut last_error = None;
    for attempt in 1..=max_attempts {
        emit(
            progress,
            ProgressEvent::AiReviewAttempt {
                patch_index: p.index,
                attempt,
                max_attempts,
            },
        );

        if attempt > 1 {
            info!(
                "Restarting AI review for patch {} (attempt {}/{})...",
                p.index, attempt, max_attempts
            );
        }

        // No database, so the cache goes where the prompt bundle already lives.
        let provider =
            crate::ai::create_provider_cached_with_inner(ai, None, run_provider.cloned())
                .await
                .context("Failed to create AI provider")?;
        let provider = decorate_provider(provider, ai, llm_semaphore, quota, &retry_budget);
        let mut patch_files = Vec::new();
        if let Some(sha) = patch_shas.get(&p.index).filter(|s| is_safe_git_rev(s)) {
            let output = crate::git_cmd::in_dir_async(&worktree.path)
                .args([
                    "diff-tree",
                    "--no-commit-id",
                    "--name-only",
                    "-r",
                    sha,
                    "--",
                ])
                .output()
                .await;
            if let Ok(out) = output
                && out.status.success()
            {
                let file_list = String::from_utf8_lossy(&out.stdout);
                for file in file_list.lines() {
                    let trimmed = file.trim().to_string();
                    if !trimmed.is_empty() {
                        patch_files.push(trimmed);
                    }
                }
            }
        }
        debug!(
            "Active patch files gathered for patch {}: {:?}",
            p.index, patch_files
        );

        let mut tools = if local_exec_enabled(
            settings.review.local_exec,
            &settings.review.local_exec_commands,
            options.current_tree,
            options.reviewing_head,
        ) {
            ToolBox::new_with_local_exec(
                worktree.path.clone(),
                settings.review.local_exec_commands.clone(),
                settings.review.local_exec_timeout_seconds,
                Arc::clone(local_exec_budget),
            )
        } else {
            ToolBox::new(worktree.path.clone())
        };
        tools.set_active_patch_files(patch_files);
        if let Some(corpus) = spec_corpus {
            tools.enable_spec_tools(Arc::clone(corpus));
        }

        if let Some(sha) = patch_shas.get(&p.index) {
            debug!("Setting virtual HEAD to {} for patch {}", sha, p.index);
            tools.set_virtual_head(sha.clone());
        }

        let prompts = PromptRegistry::new(options.prompts.clone());
        let series_range = calculate_series_range(
            all_patches,
            std::slice::from_ref(p),
            patch_shas,
            baseline_sha,
        );

        let mut worker = Worker::new(
            provider,
            std::sync::Arc::new(tools),
            prompts,
            WorkerConfig {
                project: options.project,
                max_input_tokens: ai.max_input_tokens,
                max_interactions: ai.max_interactions,
                temperature: ai.temperature,
                custom_prompt: options.custom_prompt.clone(),
                cover_letter: cover_letter.map(str::to_string),
                series_range,
                baseline_sha: Some(baseline_sha.to_string()),
                stages: stages.clone(),
                cheap: settings.review.cheap,
                skip_report: options.agent,
                report_preexisting: options.report_preexisting,
                related_preexisting: options.related_preexisting,
                effort: settings.effective_effort(),
                use_code_notes: settings.review.use_code_notes,
                code_notes_scope: settings.review.code_notes_scope,
            },
        );

        let p_index = p.index;
        let progress_cb = progress.map(|cb| {
            move |event| match event {
                crate::worker::WorkerProgressEvent::PreScreenStarted => {
                    cb(ProgressEvent::AiReviewPreScreenStarted {
                        patch_index: p_index,
                    });
                }
                crate::worker::WorkerProgressEvent::PlanningStarted => {
                    cb(ProgressEvent::AiReviewPlanningStarted {
                        patch_index: p_index,
                    });
                }
                crate::worker::WorkerProgressEvent::ReviewStarted { planned_stages } => {
                    cb(ProgressEvent::AiReviewPlanReady {
                        patch_index: p_index,
                        planned_stages,
                    });
                }
                crate::worker::WorkerProgressEvent::StageStarted { stage } => {
                    cb(ProgressEvent::AiReviewStageStarted {
                        patch_index: p_index,
                        stage,
                    });
                }
                crate::worker::WorkerProgressEvent::StageTurn {
                    stage,
                    turn,
                    max_turns,
                } => {
                    cb(ProgressEvent::AiReviewStageTurn {
                        patch_index: p_index,
                        stage,
                        turn,
                        max_turns,
                    });
                }
                crate::worker::WorkerProgressEvent::StageFinished { stage } => {
                    cb(ProgressEvent::AiReviewStageFinished {
                        patch_index: p_index,
                        stage,
                    });
                }
            }
        });

        let patchset_val = json!({
            "id": patchset_id,
            "subject": subject,
            "patches": rich_patches,
            "patch_index": Some(p.index),
            "baseline": baseline_sha,
            "known_disclosures": known_disclosures,
            "candidate_bugs": candidate_bugs,
        });

        match worker
            .run(
                patchset_val,
                progress_cb
                    .as_ref()
                    .map(|f| f as &(dyn Fn(_) + Send + Sync)),
            )
            .await
        {
            Ok(result) => {
                let inline_content = if options.agent {
                    None
                } else {
                    match extract_inline_review(p.index, result.output.as_ref()) {
                        Ok(content) => content,
                        Err(e) => {
                            error!("{}", e);
                            last_error = Some(e);
                            continue;
                        }
                    }
                };

                info!("AI review completed for patch {}.", p.index);
                emit(
                    progress,
                    ProgressEvent::AiReviewFinished {
                        patch_index: p.index,
                    },
                );

                return Ok(json!({
                    "patch_index": p.index,
                    "review": result.output,
                    "error": result.error,
                    "inline_review": inline_content,
                    "input_context": result.input_context,
                    "history": result.history,
                    "tokens_in": result.tokens_in,
                    "tokens_out": result.tokens_out,
                    "tokens_cached": result.tokens_cached
                }));
            }
            Err(e) => {
                error!(
                    "AI review for patch {} failed with exception: {}",
                    p.index, e
                );
                let stop_retrying = crate::ai::is_non_retryable_review_error(&e);
                last_error = Some(e);
                if stop_retrying {
                    break;
                }
            }
        }
    }

    emit(
        progress,
        ProgressEvent::AiReviewFailed {
            patch_index: p.index,
        },
    );
    Err(last_error.unwrap_or_else(|| anyhow!("Patch review failed")))
}

/// Formats an `anyhow::Error` chain on a single human-readable line, omitting
/// redundant inner causes whose text is already contained in an outer wrapper
/// (such as `WorkflowFailure` and `SessionFailure`, which embed `err.to_string()`
/// in their own display messages).
fn format_error_chain(err: &anyhow::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cause in err.chain() {
        let msg = cause.to_string();
        let trimmed = msg.trim();
        if !trimmed.is_empty() && parts.last().is_none_or(|prev| !prev.contains(trimmed)) {
            parts.push(trimmed.to_string());
        }
    }
    parts.join(": ")
}

/// Lists the failed patches (and any failed series design assessment) in order.
fn combined_review_error(mut errors: Vec<(i64, String)>) -> String {
    errors.sort_by_key(|(patch_index, _)| *patch_index);
    errors
        .iter()
        .map(|(patch_index, err)| {
            if *patch_index == i64::MAX {
                format!("design assessment: {err}")
            } else {
                format!("patch {patch_index}: {err}")
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn collect_touched_files_from_patches(patches: &[PatchInput]) -> Vec<String> {
    let mut touched = std::collections::BTreeSet::new();
    for p in patches {
        for path in crate::prior_context::extract_patch_touched_files(&p.diff) {
            touched.insert(path);
        }
    }
    touched.into_iter().collect()
}

fn format_series_text_for_design(
    patches: &[PatchInput],
    patch_messages: &HashMap<i64, String>,
) -> String {
    let total = patches.len();
    let mut out = String::new();
    for p in patches {
        let subj = p.subject.as_deref().unwrap_or("(no subject)");
        let author = p.author.as_deref().unwrap_or("(unknown)");
        let body = patch_messages
            .get(&p.index)
            .map(String::as_str)
            .unwrap_or(subj);
        out.push_str(&format!(
            "=== Patch {}/{}: {} ===\nAuthor: {}\n\n{}\n\n{}\n\n",
            p.index,
            total,
            subj,
            author,
            body.trim(),
            p.diff.trim_end()
        ));
    }
    out
}

fn design_prior_context(
    ctx: &crate::prior_context::PriorVersionContext,
) -> serde_json::Result<String> {
    let mut ctx = ctx.clone();
    for finding in &mut ctx.prior_findings {
        if let Some(locations) = finding.locations.as_mut() {
            locations.sort_all_objects();
        }
    }
    serde_json::to_string_pretty(&ctx)
}

#[allow(clippy::too_many_arguments)]
async fn run_local_design_assessment(
    worktree: &GitWorktree,
    settings: &Settings,
    subject: &str,
    patches: &[PatchInput],
    patch_shas: &HashMap<i64, String>,
    patch_messages: &HashMap<i64, String>,
    options: &WorkerOptions,
    baseline_sha: &str,
    llm_semaphore: &Arc<Semaphore>,
    quota: &Arc<crate::ai::quota::QuotaManager>,
    timeout_seconds: u64,
    run_provider: Option<&Arc<dyn crate::ai::AiProvider>>,
    progress: Option<&ProgressCallback<'_>>,
) -> Result<crate::workflows::design_assessment::DesignAssessmentExecution> {
    use crate::toolbox::design_tools::DesignToolState;
    use crate::workflow::WorkflowEvent;
    use crate::workflows::design_assessment::{
        DesignAssessmentRunInput, run_design_assessment_pipeline,
    };

    let resolved_baseline_sha = get_commit_hash(&worktree.path, baseline_sha)
        .await
        .with_context(|| {
            format!("design assessment requires a resolvable baseline commit ({baseline_sha})")
        })?;

    let mut series_shas = Vec::with_capacity(patches.len());
    for p in patches {
        if let Some(sha) = patch_shas.get(&p.index).or(p.commit_id.as_ref()) {
            series_shas.push(sha.clone());
        }
    }
    let excluded_commits =
        DesignToolState::collect_excluded_descendants(&worktree.path, &series_shas).await;
    let series_roots: Vec<String> = series_shas.first().cloned().into_iter().collect();

    let cutoff_ts = patches
        .iter()
        .filter_map(|p| p.date)
        .filter(|&d| d > 0)
        .min()
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let posted_date_ymd = chrono::DateTime::<chrono::Utc>::from_timestamp(cutoff_ts, 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| cutoff_ts.to_string());

    let touched_files = collect_touched_files_from_patches(patches);
    let sections = if options.project.uses_maintainers()
        && let Some(maint) = crate::maintainers::get_global_maintainers()
    {
        maint.match_files(&touched_files)
    } else {
        Vec::new()
    };

    let notes_candidate = options.prompts.join("maintainers");
    let maintainer_notes_dir = tokio::fs::metadata(&notes_candidate)
        .await
        .is_ok_and(|m| m.is_dir())
        .then_some(notes_candidate);

    let series_text = Arc::new(format_series_text_for_design(patches, patch_messages));
    let prior_parts: Vec<String> = patches
        .iter()
        .filter_map(|p| {
            p.prior_version_context
                .as_ref()
                .filter(|ctx| !ctx.is_empty_for_audit())
                .and_then(|ctx| design_prior_context(ctx).ok())
        })
        .collect();
    let prior_context_markdown = if prior_parts.is_empty() {
        "(none)".to_string()
    } else {
        prior_parts.join("\n\n")
    };

    let tool_state = Arc::new(DesignToolState {
        repo_path: worktree.path.clone(),
        baseline_sha: resolved_baseline_sha,
        cutoff_ts,
        excluded_commits,
        series_roots,
        maintainer_notes_dir,
        series_text,
    });

    let ai = &settings.ai;
    let deadline_budget = (timeout_seconds > 0).then(|| {
        let deadline = Arc::new(std::sync::Mutex::new(
            tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_seconds),
        ));
        Arc::new(crate::ai::backoff_provider::DeadlineBudget::new(deadline))
    });
    let retry_budget: Option<Arc<dyn crate::ai::backoff_provider::RetryBudget>> = deadline_budget
        .as_ref()
        .map(|b| Arc::clone(b) as Arc<dyn crate::ai::backoff_provider::RetryBudget>);

    let reasoning_effort = settings
        .effective_effort()
        .map(crate::ai::EffortMode::verification_stage_effort);
    let max_attempts = worker_max_attempts(ai);
    let mut last_error = None;

    for attempt in 1..=max_attempts {
        emit(
            progress,
            ProgressEvent::DesignReviewAttempt {
                attempt,
                max_attempts,
            },
        );
        if attempt > 1 {
            info!(
                "Restarting series design assessment (attempt {}/{})...",
                attempt, max_attempts
            );
        }

        let provider =
            crate::ai::create_provider_cached_with_inner(ai, None, run_provider.cloned())
                .await
                .context("Failed to create AI provider")?;
        let provider = decorate_provider(provider, ai, llm_semaphore, quota, &retry_budget);

        let wf_cb = progress.map(|cb| {
            move |ev: WorkflowEvent| match ev {
                WorkflowEvent::StageStarted { stage_name } => {
                    cb(ProgressEvent::DesignReviewStageStarted {
                        stage: stage_name.to_string(),
                    });
                }
                WorkflowEvent::StageTurn {
                    stage_name,
                    turn,
                    max_turns,
                } => {
                    cb(ProgressEvent::DesignReviewStageTurn {
                        stage: stage_name.to_string(),
                        turn,
                        max_turns,
                    });
                }
                WorkflowEvent::StageFinished { stage_name, .. }
                | WorkflowEvent::StageSkipped { stage_name } => {
                    cb(ProgressEvent::DesignReviewStageFinished {
                        stage: stage_name.to_string(),
                    });
                }
                _ => {}
            }
        });

        let run_input = DesignAssessmentRunInput {
            subject: subject.to_string(),
            posted_date_ymd: posted_date_ymd.clone(),
            sections: sections.clone(),
            num_patches: patches.len(),
            prior_context_markdown: prior_context_markdown.clone(),
            custom_prompt: options.custom_prompt.clone(),
            tool_state: Arc::clone(&tool_state),
            reasoning_effort,
        };

        let fut = run_design_assessment_pipeline(
            provider,
            run_input,
            wf_cb
                .as_ref()
                .map(|f| f as &(dyn Fn(WorkflowEvent) + Send + Sync)),
        );
        let outcome = if let Some(ref budget) = deadline_budget {
            // Poll via `DeadlineBudget::current_deadline_at` with a 100ms
            // minimum sleep floor so ongoing idle waits on `llm_semaphore` or
            // `quota` always exceed the 1ms credit threshold without spinning.
            tokio::pin!(fut);
            let min_poll = std::time::Duration::from_millis(100);
            loop {
                let now = tokio::time::Instant::now();
                let target = budget.current_deadline_at(now).max(now + min_poll);
                tokio::select! {
                    res = &mut fut => break res,
                    () = tokio::time::sleep_until(target) => {
                        let check_now = tokio::time::Instant::now();
                        if budget.current_deadline_at(check_now) <= check_now {
                            break Err(anyhow!("Design assessment timed out after {}s", timeout_seconds));
                        }
                    }
                }
            }
        } else {
            fut.await
        };

        match outcome {
            Ok(exec) => {
                info!("Series design assessment completed.");
                return Ok(exec);
            }
            Err(e) => {
                error!("Series design assessment failed: {}", e);
                let stop_retrying = crate::ai::is_non_retryable_review_error(&e);
                last_error = Some(e);
                if stop_retrying {
                    break;
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow!("Design assessment failed")))
}

/// Records a patch whose review failed, so the report does not present it as
/// reviewed.
fn mark_patch_review_incomplete(patches: &mut [Value], patch_index: i64, error: &str) {
    if let Some(patch) = patches
        .iter_mut()
        .find(|patch| patch["index"].as_i64() == Some(patch_index))
        && let Some(fields) = patch.as_object_mut()
    {
        fields.insert("review_status".into(), json!("incomplete"));
        fields.insert("review_error".into(), json!(error));
    }
}

/// Offsets `log_start` and `log_end` on each stage in `review_map` by
/// `history_offset` so stage transcript bounds align with `combined_history`.
fn offset_review_map_log_bounds(map: &Value, history_offset: usize) -> Value {
    let offset = u64::try_from(history_offset).unwrap_or(u64::MAX);
    if offset == 0 {
        return map.clone();
    }
    let mut adjusted = map.clone();
    if let Some(stages) = adjusted.get_mut("stages").and_then(Value::as_array_mut) {
        for stage in stages {
            if let Some(start) = stage.get("log_start").and_then(Value::as_u64) {
                stage["log_start"] = json!(start.saturating_add(offset));
            }
            if let Some(end) = stage.get("log_end").and_then(Value::as_u64) {
                stage["log_end"] = json!(end.saturating_add(offset));
            }
        }
    }
    adjusted
}

fn attach_patch_review_map(patches: &mut [Value], patch_index: i64, review_map: Value) {
    if let Some(patch) = patches
        .iter_mut()
        .find(|patch| patch["index"].as_i64() == Some(patch_index))
        && let Some(fields) = patch.as_object_mut()
    {
        fields.insert("review_map".into(), review_map);
    }
}

/// Appends a single patch's inline review to `combined_inline`, prefixing a
/// patch header banner when multiple patches are reviewed and skipping empty
/// or clean (`"No issues found."`) inline blocks.
fn append_patch_inline_review(
    combined_inline: &mut String,
    patch_index: i64,
    patch_subject: &str,
    total_patches: usize,
    inline_review: Option<&str>,
) {
    if let Some(inline) = inline_review
        && !inline.trim().is_empty()
        && inline.trim() != "No issues found."
    {
        if !combined_inline.is_empty() {
            combined_inline.push_str("\n\n");
        }
        if total_patches > 1 {
            combined_inline.push_str(&format!(
                "--- Patch [{}]: {} ---\n",
                patch_index, patch_subject
            ));
        }
        combined_inline.push_str(inline.trim());
    }
}

/// Assembles the combined review payload for a review.
///
/// Pre-existing concerns are preserved in the payload so that daemon-spawned
/// worker reviews can hand them to the standalone Linux bug pipeline for
/// verification, deduplication, and database tracking.
#[allow(clippy::too_many_arguments)]
fn build_review_output(
    summary: String,
    findings: Vec<Value>,
    concerns: Vec<Value>,
    dismissed_concerns: Vec<Value>,
    prior_resolutions: Vec<Value>,
    concerns_count: u64,
    dismissed_concerns_count: u64,
    review_map: Option<Value>,
) -> Value {
    let mut out = json!({
        "summary": summary,
        "findings": findings,
        "concerns": concerns,
        "dismissed_concerns": dismissed_concerns,
        "prior_resolutions": prior_resolutions,
        "concerns_count": concerns_count,
        "dismissed_concerns_count": dismissed_concerns_count
    });
    if let Some(map) = review_map
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("review_map".to_string(), map);
    }
    out
}

/// Deduplicates related pre-existing bugs in `res` against bugs already
/// reported by earlier patches in `already_reported`, removing any duplicate's
/// inlined comment block from `res["inline_review"]` and
/// `res["review"]["review_inline"]`. When `strip_placeholders` is true
/// (standalone CLI mode where no database footnote links are composed), also
/// strips any remaining `[BUG_REF]` placeholders from the inline review text.
fn dedup_series_related_preexisting(
    res: &mut Value,
    already_reported: &[Value],
    strip_placeholders: bool,
) {
    let mut dropped_indices = Vec::new();
    let mut kept_indices = Vec::new();
    let mut all_dropped = false;
    let mut has_any_findings = false;

    if let Some(review_obj) = res.get_mut("review").and_then(Value::as_object_mut) {
        has_any_findings = review_obj
            .get("findings")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        if let Some(items) = review_obj
            .get_mut("related_preexisting")
            .and_then(Value::as_array_mut)
            && !items.is_empty()
        {
            let mut kept = Vec::with_capacity(items.len());
            let mut dropped = Vec::new();
            for (old_idx, mut item) in std::mem::take(items).into_iter().enumerate() {
                let key = crate::related_preexisting::BugKey::from_item(&item);
                let bug_id = item.get("bug_id").and_then(Value::as_i64);
                let is_dup = already_reported.iter().any(|prev| {
                    let prev_key = crate::related_preexisting::BugKey::from_item(prev);
                    let prev_bug_id = prev.get("bug_id").and_then(Value::as_i64);
                    prev_key.is_same_bug(&key) || (bug_id.is_some() && bug_id == prev_bug_id)
                });
                if is_dup {
                    if let Some(map) = item.as_object_mut() {
                        map.insert(
                            "dismissed_by".to_string(),
                            Value::String("series_dedup".to_string()),
                        );
                        map.insert(
                            "dismissed_reason".to_string(),
                            Value::String(
                                "Already reported on an earlier patch in this series.".to_string(),
                            ),
                        );
                    }
                    dropped_indices.push(old_idx);
                    dropped.push(item);
                } else {
                    kept_indices.push(old_idx);
                    kept.push(item);
                }
            }
            all_dropped = kept.is_empty() && !dropped.is_empty();
            *items = kept;
            if !dropped.is_empty() {
                let dismissed = review_obj
                    .entry("related_preexisting_dismissed")
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = dismissed.as_array_mut() {
                    arr.extend(dropped);
                }
            }
        }
    }

    let rewrite_inline = |text: &str| -> String {
        let mut s = if all_dropped && !has_any_findings {
            "No issues found.".to_string()
        } else {
            let mut cur = text.to_string();
            for &d_idx in &dropped_indices {
                let ph = crate::related_preexisting::bug_ref_placeholder(d_idx);
                cur = crate::related_preexisting::remove_inline_comment_with_placeholder(&cur, &ph);
            }
            for (new_idx, &old_idx) in kept_indices.iter().enumerate() {
                if new_idx != old_idx {
                    let old_ph = crate::related_preexisting::bug_ref_placeholder(old_idx);
                    let new_ph = crate::related_preexisting::bug_ref_placeholder(new_idx);
                    cur = cur.replace(&old_ph, &new_ph);
                }
            }
            cur
        };
        if strip_placeholders && s.contains("[BUG_REF") {
            s = crate::related_preexisting::strip_all_bug_ref_placeholders(&s);
        }
        s
    };

    if (!dropped_indices.is_empty() || strip_placeholders)
        && let Some(inline_str) = res
            .get("inline_review")
            .and_then(Value::as_str)
            .map(str::to_string)
    {
        let updated = rewrite_inline(&inline_str);
        res["inline_review"] = Value::String(updated.clone());
        if let Some(review_obj) = res.get_mut("review").and_then(Value::as_object_mut)
            && review_obj.contains_key("review_inline")
        {
            review_obj.insert("review_inline".to_string(), Value::String(updated));
        }
    }
}

/// Appends one patch's related pre-existing bugs (reported and dismissed)
/// to the series-wide lists, tagged with the patch they belong to.
fn merge_related_preexisting(
    review: &Value,
    patch_index: i64,
    patch_subject: &str,
    reported: &mut Vec<Value>,
    dismissed: &mut Vec<Value>,
) {
    for (key, combined) in [
        ("related_preexisting", reported),
        ("related_preexisting_dismissed", dismissed),
    ] {
        for item in review
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let mut item_val = item.clone();
            item_val["patch_index"] = json!(patch_index);
            item_val["patch_subject"] = json!(patch_subject);
            combined.push(item_val);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_worker_in_worktree(
    worktree: &GitWorktree,
    settings: &Settings,
    concurrency: usize,
    timeout_seconds: u64,
    patchset_id: i64,
    subject: String,
    patches: Vec<PatchInput>,
    known_disclosures: &[crate::related_preexisting::BugKey],
    candidate_bugs: &[Value],
    baseline_arg: &str,
    baseline_sha: &str,
    options: &WorkerOptions,
    cover_letter: Option<&str>,
    progress: Option<&ProgressCallback<'_>>,
) -> Result<Value> {
    debug!("Worktree at {:?}", worktree.path);
    debug!("Found {} patches total", patches.len());

    let mut patch_results = Vec::new();
    let mut patch_shas = HashMap::new();
    let mut patch_shows = HashMap::new();
    let mut patch_messages = HashMap::new();

    let all_applied = if options.current_tree {
        for p in &patches {
            if let Some(sha) = &p.commit_id {
                patch_shas.insert(p.index, sha.clone());
                if let Ok(show) = worktree.get_commit_show(sha).await {
                    patch_shows.insert(p.index, show);
                }
                if let Ok(msg) = worktree.get_commit_message(sha).await {
                    patch_messages.insert(p.index, msg);
                }
            }
            patch_results.push(json!({
                "index": p.index,
                "status": "present",
                "method": "current-tree",
                "subject": p.subject.clone()
            }));
        }
        true
    } else if let Some(commit_hash) = &options.review_commit {
        debug!("Directly reviewing commit {}", commit_hash);
        for p in &patches {
            if let Some(sha) = &p.commit_id {
                patch_shas.insert(p.index, sha.clone());
            }
        }
        if let Some(idx) = options.review_patch_index {
            patch_shas.insert(idx, commit_hash.clone());
            if let Ok(show) = worktree.get_commit_show(commit_hash).await {
                patch_shows.insert(idx, show);
            }
            let subject = patches
                .iter()
                .find(|p| p.index == idx)
                .and_then(|p| p.subject.clone());
            patch_results.push(json!({
                "index": idx,
                "status": "applied",
                "method": "pre-applied",
                "subject": subject
            }));
        }
        true
    } else {
        info!(
            "Applying all {} patches to validate series...",
            patches.len()
        );
        let mut applied = true;

        let is_sha_patch = |patch: &PatchInput| {
            patch.commit_id.is_some()
                || patch
                    .message_id
                    .as_deref()
                    .is_some_and(|m| m.len() == 40 && m.chars().all(|c| c.is_ascii_hexdigit()))
        };

        for (i, p) in patches.iter().enumerate() {
            emit(
                progress,
                ProgressEvent::ApplyingPatch {
                    index: p.index,
                    total: patches.len(),
                    subject: p.subject.clone().unwrap_or_else(|| "patch".to_string()),
                },
            );

            let skip_checkout = patches.get(i + 1).is_none_or(is_sha_patch);
            let success = apply_single_patch_with_mode(
                worktree,
                p,
                skip_checkout,
                &mut patch_shas,
                &mut patch_shows,
                &mut patch_messages,
                &mut patch_results,
            )
            .await;

            if success {
                emit(progress, ProgressEvent::PatchApplied { index: p.index });
            } else {
                applied = false;
                let error = patch_results
                    .last()
                    .and_then(|p| p.get("error"))
                    .and_then(|e| e.as_str())
                    .unwrap_or("patch application failed")
                    .to_string();
                emit(
                    progress,
                    ProgressEvent::PatchFailed {
                        index: p.index,
                        error,
                    },
                );
            }
        }
        applied
    };

    let mut patches_to_review: Vec<PatchInput> =
        if let Some(target_idx) = options.review_patch_index {
            patches
                .iter()
                .filter(|p| p.index == target_idx)
                .cloned()
                .collect()
        } else {
            patches.clone()
        };

    if settings.ai.no_ai {
        info!("Skipping AI review due to --no-ai flag.");
        patches_to_review.clear();
    }

    if !all_applied {
        info!("Not all patches applied successfully. Skipping AI review.");
        return Ok(json!({
            "patchset_id": patchset_id,
            "baseline": baseline_arg,
            "patches": patch_results,
            "error": "Patch application failed"
        }));
    }

    if patches_to_review.is_empty() {
        info!("No patches matched review index or list empty. Skipping AI review.");
        return Ok(json!({
            "patchset_id": patchset_id,
            "baseline": baseline_arg,
            "patches": patch_results,
            "review": null,
            "input_context": "",
            "tokens_in": 0,
            "tokens_out": 0,
            "tokens_cached": 0
        }));
    }

    // One patch-series review shares a single Codex capability refresh across
    // its patches, stages, retries, and optional series design assessment.
    // Each attempt still gets its own response-cache wrapper below.
    let run_provider = if settings.ai.provider.eq_ignore_ascii_case("codex-cli") {
        Some(crate::ai::create_provider_from_ai(&settings.ai)?)
    } else {
        None
    };
    let run_design = options.current_tree && settings.review.design;

    info!(
        "Patches applied. Starting AI reviews for {} patches{}...",
        patches_to_review.len(),
        if run_design {
            " + series design assessment"
        } else {
            ""
        }
    );
    if run_design {
        emit(
            progress,
            ProgressEvent::DesignReviewQueued {
                subject: subject.clone(),
            },
        );
    }
    emit(
        progress,
        ProgressEvent::AiReviewStarted {
            patches: patches_to_review.len(),
        },
    );

    let rich_patches: Vec<Value> = patches
        .iter()
        .map(|p| {
            let date_str = if let Some(ts) = p.date {
                use chrono::{TimeZone, Utc};
                Utc.timestamp_opt(ts, 0)
                    .single()
                    .map(|dt| dt.to_rfc2822())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            json!({
                "index": p.index,
                "subject": p.subject,
                "author": p.author,
                "date_string": date_str,
                "diff": p.diff,
                "commit_id": patch_shas.get(&p.index).cloned().or_else(|| p.commit_id.clone()),
                "git_show": patch_shows.get(&p.index).cloned(),
                "commit_message_full": patch_messages.get(&p.index).cloned(),
                "prior_version_context": p.prior_version_context,
            })
        })
        .collect();

    // Cap in-flight model calls across the whole run. The patch fan-out below
    // is bounded by `concurrency`; each patch then fans its stages out
    // concurrently on top of that, so without a shared ceiling the number of
    // simultaneous requests is unbounded.
    let llm_semaphore = Arc::new(Semaphore::new(
        crate::ai::concurrency_limited_provider::llm_permits(concurrency),
    ));
    // Shared so a rate-limit response from one request backs the whole run off.
    let quota = Arc::new(crate::ai::quota::QuotaManager::with_limits(
        settings.ai.max_rps,
        settings.ai.max_tpm,
    ));
    // One build budget for the whole review, shared by every patch and retry.
    let local_exec_budget = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // These warnings depend only on the run, so emit them once rather than
    // once per patch and retry. Daemon workers never set `current_tree` and
    // Settings::validate_for_daemon already warned at startup.
    if settings.review.local_exec && options.current_tree {
        let has_allowlist = settings
            .review
            .local_exec_commands
            .iter()
            .any(|c| !c.trim().is_empty());
        if !has_allowlist {
            tracing::warn!(
                "local_exec is enabled but local_exec_commands has no non-empty command; build/compile verification is disabled"
            );
        } else if !options.reviewing_head {
            tracing::warn!(
                "local_exec is enabled but not offered for this review: it requires a single-commit sashiko review HEAD against the operator's own checkout"
            );
        }
    }

    // Load configured external documentation sources and sliced specification notes once
    // before fanning out patches, off the async runtime thread.
    let doc_sources = settings.review.docs.clone();
    let prompts_for_docs = options.prompts.clone();
    let spec_corpus = tokio::task::spawn_blocking(move || {
        crate::toolbox::spec_tools::IndexedSpecCorpus::load_sources(
            &doc_sources,
            Some(&prompts_for_docs),
        )
    })
    .await
    .unwrap_or_else(|err| {
        tracing::warn!("External documentation loader task failed: {err}");
        None
    });

    // Execute patch reviews concurrently with a limit
    let review_futures: Vec<_> = patches_to_review
        .iter()
        .map(|p| {
            let rich_patches = &rich_patches;
            let patch_shas = &patch_shas;
            let options = &options;
            let subject = &subject;
            let all_patches = &patches;
            let llm_semaphore = &llm_semaphore;
            let quota = &quota;
            let local_exec_budget = &local_exec_budget;
            let run_provider = run_provider.as_ref();
            let spec_corpus = spec_corpus.as_ref();
            async move {
                let result = review_single_patch(
                    worktree,
                    settings,
                    patchset_id,
                    subject,
                    p,
                    all_patches,
                    rich_patches,
                    known_disclosures,
                    candidate_bugs,
                    patch_shas,
                    options,
                    cover_letter,
                    baseline_sha,
                    llm_semaphore,
                    quota,
                    spec_corpus,
                    timeout_seconds,
                    local_exec_budget,
                    run_provider,
                    progress,
                )
                .await;
                (p.index, result)
            }
        })
        .collect();
    let futures_stream = futures_util::stream::iter(review_futures);

    // A failed patch must not discard the reviews of the other patches, so
    // collect every result and report the failures alongside them.
    let mut results = Vec::new();
    let mut review_errors = Vec::new();
    let mut failed_outcomes = Vec::new();
    let mut patch_results_local = std::mem::take(&mut patch_results);

    let patch_reviews_fut = async {
        let mut buffered = futures_stream.buffer_unordered(concurrency);
        while let Some((patch_index, result)) = buffered.next().await {
            match result {
                Ok(res) => results.push(res),
                Err(err) => {
                    if let Some(wf) = err.downcast_ref::<crate::workflow::WorkflowFailure>() {
                        failed_outcomes.push((patch_index, wf.outcome.clone()));
                    }
                    let err = format_error_chain(&err);
                    mark_patch_review_incomplete(&mut patch_results_local, patch_index, &err);
                    review_errors.push((patch_index, err));
                }
            }
        }
    };

    let design_fut = async {
        if !run_design {
            return None;
        }
        let res = run_local_design_assessment(
            worktree,
            settings,
            &subject,
            &patches,
            &patch_shas,
            &patch_messages,
            options,
            baseline_sha,
            &llm_semaphore,
            &quota,
            timeout_seconds,
            run_provider.as_ref(),
            progress,
        )
        .await;
        match &res {
            Ok(_) => emit(progress, ProgressEvent::DesignReviewFinished),
            Err(_) => emit(progress, ProgressEvent::DesignReviewFailed),
        }
        Some(res)
    };

    let (_, design_outcome) = tokio::join!(patch_reviews_fut, design_fut);
    let mut patch_results = patch_results_local;

    let mut design_exec = None;
    if let Some(res) = design_outcome {
        match res {
            Ok(exec) => design_exec = Some(exec),
            Err(err) => {
                if let Some(wf) = err.downcast_ref::<crate::workflow::WorkflowFailure>() {
                    failed_outcomes.push((i64::MAX, wf.outcome.clone()));
                }
                review_errors.push((i64::MAX, format_error_chain(&err)));
            }
        }
    }

    results.sort_by_key(|res| res["patch_index"].as_i64().unwrap_or(0));
    failed_outcomes.sort_by_key(|(idx, _)| *idx);

    // Aggregate findings, inline reviews, history, input context, and concern counts
    let mut combined_summary = String::new();
    let mut combined_findings = Vec::new();
    let mut combined_concerns = Vec::new();
    let mut combined_dismissed_concerns = Vec::new();
    let mut combined_failed_stages = Vec::new();
    let mut combined_related = Vec::new();
    let mut combined_related_dismissed = Vec::new();
    let mut combined_prior_resolutions = Vec::new();
    let mut combined_inline = String::new();
    let mut combined_history = Vec::new();
    let mut combined_input_context = String::new();
    let mut single_review_map = None;
    let mut total_tokens_in: u64 = 0;
    let mut total_tokens_out: u64 = 0;
    let mut total_tokens_cached: u64 = 0;
    let mut total_concerns_count: u64 = 0;
    let mut total_dismissed_concerns_count: u64 = 0;

    for (_idx, failed) in failed_outcomes {
        total_tokens_in = total_tokens_in.saturating_add(u64::from(failed.tokens_in));
        total_tokens_out = total_tokens_out.saturating_add(u64::from(failed.tokens_out));
        total_tokens_cached = total_tokens_cached.saturating_add(u64::from(failed.tokens_cached));
        for msg in failed.history {
            if let Ok(val) = serde_json::to_value(msg) {
                combined_history.push(val);
            }
        }
    }

    for mut res in results {
        let p_idx = res["patch_index"].as_i64().unwrap_or(0);
        let history_offset = combined_history.len();
        let patch_subject = patches_to_review
            .iter()
            .find(|p| p.index == p_idx)
            .and_then(|p| p.subject.as_ref())
            .cloned()
            .unwrap_or_default();

        dedup_series_related_preexisting(&mut res, &combined_related, patchset_id == 0);

        if let Some(review) = res.get("review") {
            if let Some(summary) = review.get("summary").and_then(|v| v.as_str())
                && !summary.trim().is_empty()
            {
                if !combined_summary.is_empty() {
                    combined_summary.push_str("\n\n");
                }
                if patches_to_review.len() > 1 {
                    combined_summary.push_str(&format!("Patch [{}]: {}", p_idx, summary.trim()));
                } else {
                    combined_summary.push_str(summary.trim());
                }
            }
            if let Some(findings) = review.get("findings").and_then(|v| v.as_array()) {
                for f in findings {
                    let mut finding_val = f.clone();
                    finding_val["patch_index"] = json!(p_idx);
                    finding_val["patch_subject"] = json!(patch_subject);
                    combined_findings.push(finding_val);
                }
            }
            if let Some(concerns) = review.get("concerns").and_then(|v| v.as_array()) {
                for c in concerns {
                    let mut concern_val = c.clone();
                    concern_val["patch_index"] = json!(p_idx);
                    concern_val["patch_subject"] = json!(patch_subject);
                    combined_concerns.push(concern_val);
                }
            }
            if let Some(dismissed) = review.get("dismissed_concerns").and_then(|v| v.as_array()) {
                combined_dismissed_concerns.extend(dismissed.clone());
            }
            if let Some(failed) = review.get("failed_stages").and_then(|v| v.as_array()) {
                for f in failed {
                    let mut failed_val = f.clone();
                    failed_val["patch_index"] = json!(p_idx);
                    failed_val["patch_subject"] = json!(patch_subject);
                    combined_failed_stages.push(failed_val);
                }
            }
            merge_related_preexisting(
                review,
                p_idx,
                &patch_subject,
                &mut combined_related,
                &mut combined_related_dismissed,
            );
            if let Some(resolutions) = review.get("prior_resolutions").and_then(|v| v.as_array()) {
                for r in resolutions {
                    let mut r_val = r.clone();
                    r_val["patch_index"] = json!(p_idx);
                    r_val["patch_subject"] = json!(patch_subject);
                    combined_prior_resolutions.push(r_val);
                }
            }

            if let Some(cc) = review.get("concerns_count").and_then(|v| v.as_u64()) {
                total_concerns_count = total_concerns_count.saturating_add(cc);
            }
            if let Some(dcc) = review
                .get("dismissed_concerns_count")
                .and_then(|v| v.as_u64())
            {
                total_dismissed_concerns_count = total_dismissed_concerns_count.saturating_add(dcc);
            }
            if let Some(map) = review.get("review_map").filter(|v| !v.is_null()) {
                let adjusted_map = offset_review_map_log_bounds(map, history_offset);
                attach_patch_review_map(&mut patch_results, p_idx, adjusted_map.clone());
                if patches_to_review.len() == 1 {
                    single_review_map = Some(adjusted_map);
                }
            }
        }

        append_patch_inline_review(
            &mut combined_inline,
            p_idx,
            &patch_subject,
            patches_to_review.len(),
            res["inline_review"].as_str(),
        );

        if let Some(hist) = res.get("history").and_then(|h| h.as_array()) {
            combined_history.extend(hist.clone());
        }

        if let Some(inp) = res["input_context"].as_str()
            && !inp.is_empty()
        {
            if !combined_input_context.is_empty() {
                combined_input_context.push_str("\n\n");
            }
            combined_input_context.push_str(inp);
        }

        total_tokens_in = total_tokens_in.saturating_add(res["tokens_in"].as_u64().unwrap_or(0));
        total_tokens_out = total_tokens_out.saturating_add(res["tokens_out"].as_u64().unwrap_or(0));
        total_tokens_cached =
            total_tokens_cached.saturating_add(res["tokens_cached"].as_u64().unwrap_or(0));
    }

    let mut review_output = build_review_output(
        combined_summary,
        combined_findings,
        combined_concerns,
        combined_dismissed_concerns,
        combined_prior_resolutions,
        total_concerns_count,
        total_dismissed_concerns_count,
        single_review_map,
    );
    // The daemon reserves and mails the related bugs from here, so they must
    // survive the merge of the per-patch outputs.
    if let Some(obj) = review_output.as_object_mut() {
        obj.insert("related_preexisting".to_string(), json!(combined_related));
        obj.insert(
            "related_preexisting_dismissed".to_string(),
            json!(combined_related_dismissed),
        );
        obj.insert("failed_stages".to_string(), json!(combined_failed_stages));
        if let Some(exec) = design_exec {
            total_tokens_in = total_tokens_in.saturating_add(exec.tokens_in);
            total_tokens_out = total_tokens_out.saturating_add(exec.tokens_out);
            total_tokens_cached = total_tokens_cached.saturating_add(exec.tokens_cached);
            combined_history.extend(exec.history);
            if let Ok(val) = serde_json::to_value(&exec.result) {
                obj.insert("design_assessment".to_string(), val);
            }
        }
    }

    let mut combined_result = json!({
        "patchset_id": patchset_id,
        "baseline": baseline_arg,
        "patches": patch_results,
        "review": review_output,
        "inline_review": if options.agent {
            String::new()
        } else if combined_inline.is_empty() && review_errors.is_empty() {
            "No issues found.".to_string()
        } else {
            combined_inline
        },
        "history": combined_history,
        "input_context": combined_input_context,
        "tokens_in": total_tokens_in,
        "tokens_out": total_tokens_out,
        "tokens_cached": total_tokens_cached
    });

    if !review_errors.is_empty()
        && let Some(fields) = combined_result.as_object_mut()
    {
        fields.insert("partial".into(), json!(true));
        fields.insert("error".into(), json!(combined_review_error(review_errors)));
    }

    Ok(combined_result)
}

pub async fn run_worker_from_stdin(options: WorkerOptions, settings: &Settings) -> Result<Value> {
    let mut buffer = String::new();
    if std::io::stdin().read_line(&mut buffer)? == 0 {
        return Err(anyhow!("No input provided on stdin"));
    }
    let input: ReviewInput = serde_json::from_str(&buffer)?;
    run_worker(input, options, settings, Some(&progress_to_stderr)).await
}

/// The line prefix `progress_to_stderr` writes and `sashiko-cli local` keys
/// on when it streams the worker's stderr.
pub const PROGRESS_LINE_PREFIX: &str = "progress: ";

/// Renders the AI-phase events as plain lines on stderr, one per event, for
/// the worker subprocess. Its parent owns the terminal and decides what to
/// show; without these lines the whole AI phase is silent from outside, and a
/// slow review is indistinguishable from a hung one.
pub fn progress_to_stderr(event: ProgressEvent) {
    if let Some(line) = progress_line(event) {
        eprintln!("{PROGRESS_LINE_PREFIX}{line}");
    }
}

/// The text after the prefix for an AI-phase event; `None` for the events
/// the worker's log lines already cover.
pub fn progress_line(event: ProgressEvent) -> Option<String> {
    let line = match event {
        ProgressEvent::AiReviewStarted { patches } => format!(
            "reviewing {} patch{}",
            patches,
            if patches == 1 { "" } else { "es" }
        ),
        ProgressEvent::AiReviewPreScreenStarted { patch_index } => {
            format!("patch {patch_index}: pre-screen")
        }
        ProgressEvent::AiReviewPlanningStarted { patch_index } => {
            format!("patch {patch_index}: planning")
        }
        ProgressEvent::AiReviewPlanReady {
            patch_index,
            planned_stages,
        } => format!("patch {patch_index}: stages {}", planned_stages.join(", ")),
        ProgressEvent::AiReviewStageStarted { patch_index, stage } => {
            format!("patch {patch_index}: {stage} started")
        }
        ProgressEvent::AiReviewStageTurn {
            patch_index,
            stage,
            turn,
            max_turns,
        } => format!("patch {patch_index}: {stage} turn {turn}/{max_turns}"),
        ProgressEvent::AiReviewStageFinished { patch_index, stage } => {
            format!("patch {patch_index}: {stage} finished")
        }
        ProgressEvent::AiReviewAttempt {
            patch_index,
            attempt,
            max_attempts,
        } if attempt > 1 => format!("patch {patch_index}: retry {attempt}/{max_attempts}"),
        ProgressEvent::AiReviewFinished { patch_index } => format!("patch {patch_index}: done"),
        ProgressEvent::AiReviewFailed { patch_index } => format!("patch {patch_index}: incomplete"),
        ProgressEvent::DesignReviewStageStarted { stage } => format!("design: {stage} started"),
        ProgressEvent::DesignReviewStageTurn {
            stage,
            turn,
            max_turns,
        } => format!("design: {stage} turn {turn}/{max_turns}"),
        ProgressEvent::DesignReviewStageFinished { stage } => format!("design: {stage} finished"),
        ProgressEvent::DesignReviewAttempt {
            attempt,
            max_attempts,
        } if attempt > 1 => format!("design: retry {attempt}/{max_attempts}"),
        ProgressEvent::DesignReviewFinished => "design: done".to_string(),
        ProgressEvent::DesignReviewFailed => "design: incomplete".to_string(),
        _ => return None,
    };
    Some(line)
}

pub fn result_has_error(result: &Value) -> bool {
    result
        .get("error")
        .and_then(|e| e.as_str())
        .map(|e| !e.is_empty())
        .unwrap_or(false)
}

/// The failed stages of every patch review, each stamped with its patch.
pub fn result_failed_stages(result: &Value) -> &[Value] {
    result
        .get("review")
        .and_then(|review| review.get("failed_stages"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// True when a patch's review failed or had a failed stage.
pub fn result_is_incomplete(result: &Value) -> bool {
    result_has_error(result) || !result_failed_stages(result).is_empty()
}

pub fn result_has_high_or_critical_findings(result: &Value) -> bool {
    let Some(findings) = result
        .get("review")
        .and_then(|review| review.get("findings"))
        .and_then(|f| f.as_array())
    else {
        return false;
    };

    findings.iter().any(|finding| {
        let is_new = !finding
            .get("preexisting")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let severity = finding
            .get("severity")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        is_new && matches!(severity.as_str(), "critical" | "high")
    })
}

/// Formats a local review result as a concise, machine-friendly JSON payload for
/// `--agent` mode, omitting internal LLM conversation history, raw prompt context,
/// dismissed concerns, and human-formatted inline reports.
pub fn format_agent_review_output(result: &Value) -> Value {
    let findings = result
        .get("review")
        .and_then(|r| r.get("findings"))
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let concerns = result
        .get("review")
        .and_then(|r| r.get("concerns"))
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();

    let status = if result_has_error(result) {
        "error"
    } else if result_is_incomplete(result) {
        "incomplete"
    } else if !findings.is_empty() {
        "issues_found"
    } else {
        "clean"
    };

    let patches: Vec<Value> = result
        .get("patches")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|p| {
                    let mut p_val = p.clone();
                    if let Some(map) = p_val.as_object_mut() {
                        map.remove("review_map");
                    }
                    p_val
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = json!({
        "status": status,
        "baseline": result.get("baseline").cloned().unwrap_or(Value::Null),
        "patches": patches,
        "findings": findings,
        "concerns": concerns,
        "tokens_in": result.get("tokens_in").and_then(|v| v.as_u64()).unwrap_or(0),
        "tokens_out": result.get("tokens_out").and_then(|v| v.as_u64()).unwrap_or(0),
        "tokens_cached": result.get("tokens_cached").and_then(|v| v.as_u64()).unwrap_or(0),
    });

    if let Some(obj) = out.as_object_mut() {
        if let Some(related) = result
            .get("review")
            .and_then(|r| r.get("related_preexisting"))
            .filter(|v| v.as_array().is_some_and(|items| !items.is_empty()))
        {
            obj.insert("related_preexisting".into(), related.clone());
        }
        if let Some(design_val) = result
            .get("review")
            .and_then(|r| r.get("design_assessment"))
        {
            let concise = serde_json::from_value::<
                crate::workflows::design_assessment::DesignAssessmentResult,
            >(design_val.clone())
            .map(|da| da.to_agent_value())
            .unwrap_or_else(|_| design_val.clone());
            obj.insert("design_assessment".into(), concise);
        }
        if let Some(partial) = result.get("partial") {
            obj.insert("partial".into(), partial.clone());
        }
        let failed_stages = result_failed_stages(result);
        if !failed_stages.is_empty() {
            obj.insert("failed_stages".into(), json!(failed_stages));
        }
        if let Some(err) = result.get("error")
            && !err.is_null()
        {
            obj.insert("error".into(), err.clone());
        }
    }

    out
}

#[allow(dead_code)]
async fn apply_single_patch(
    worktree: &GitWorktree,
    p: &PatchInput,
    patch_shas: &mut HashMap<i64, String>,
    patch_shows: &mut HashMap<i64, String>,
    patch_messages: &mut HashMap<i64, String>,
    patch_results: &mut Vec<Value>,
) -> bool {
    apply_single_patch_with_mode(
        worktree,
        p,
        false,
        patch_shas,
        patch_shows,
        patch_messages,
        patch_results,
    )
    .await
}

async fn apply_single_patch_with_mode(
    worktree: &GitWorktree,
    p: &PatchInput,
    skip_checkout: bool,
    patch_shas: &mut HashMap<i64, String>,
    patch_shows: &mut HashMap<i64, String>,
    patch_messages: &mut HashMap<i64, String>,
    patch_results: &mut Vec<Value>,
) -> bool {
    if let Some(sha) = &p.commit_id {
        debug!(
            "Patch {} is identified by commit ID {}, attempting direct checkout...",
            p.index, sha
        );
        return checkout_patch(
            worktree,
            p,
            sha,
            "checkout",
            skip_checkout,
            patch_shas,
            patch_shows,
            patch_messages,
            patch_results,
        )
        .await;
    }

    if let Some(sha) = &p.message_id
        && sha.len() == 40
        && sha.chars().all(|c| c.is_ascii_hexdigit())
    {
        debug!(
            "Patch {} message_id looks like a SHA {}, checking out...",
            p.index, sha
        );
        return checkout_patch(
            worktree,
            p,
            sha,
            "checkout",
            skip_checkout,
            patch_shas,
            patch_shows,
            patch_messages,
            patch_results,
        )
        .await;
    }

    if let (Some(author), Some(subject)) = (&p.author, &p.subject) {
        let date_str = if let Some(ts) = p.date {
            use chrono::{TimeZone, Utc};
            Utc.timestamp_opt(ts, 0)
                .single()
                .map(|dt| dt.to_rfc2822())
                .unwrap_or_default()
        } else {
            String::new()
        };

        let mbox = format!(
            "From: {}\nDate: {}\nSubject: {}\n\n{}\n",
            author, date_str, subject, p.diff
        );

        match worktree.apply_patch(&mbox).await {
            Ok(_) => {
                if let Ok(sha) = get_commit_hash(&worktree.path, "HEAD").await {
                    patch_shas.insert(p.index, sha.clone());
                    if let Ok(show) = worktree.get_commit_show(&sha).await {
                        patch_shows.insert(p.index, show);
                    }
                    if let Ok(msg) = worktree.get_commit_message(&sha).await {
                        patch_messages.insert(p.index, msg);
                    }
                }
                patch_results.push(json!({
                    "index": p.index,
                    "status": "applied",
                    "method": "git-am",
                    "subject": p.subject.clone()
                }));
                return true;
            }
            Err(e) => {
                error!("git am failed: {}", e);
                patch_results.push(json!({
                    "index": p.index,
                    "status": "error",
                    "method": "git-am",
                    "subject": p.subject.clone(),
                    "error": e.to_string()
                }));
                return false;
            }
        }
    }

    patch_results.push(json!({
        "index": p.index,
        "status": "error",
        "method": "unknown",
        "error": "Missing author or subject for am apply"
    }));
    false
}

#[allow(clippy::too_many_arguments)]
async fn checkout_patch(
    worktree: &GitWorktree,
    p: &PatchInput,
    sha: &str,
    method: &str,
    skip_checkout: bool,
    patch_shas: &mut HashMap<i64, String>,
    patch_shows: &mut HashMap<i64, String>,
    patch_messages: &mut HashMap<i64, String>,
    patch_results: &mut Vec<Value>,
) -> bool {
    let resolved = if skip_checkout {
        get_commit_hash(&worktree.path, sha).await.map(|_| ())
    } else {
        worktree.reset_hard(sha).await
    };
    match resolved {
        Ok(_) => {
            if let Ok(show) = worktree.get_commit_show(sha).await {
                patch_shows.insert(p.index, show);
            }
            if let Ok(msg) = worktree.get_commit_message(sha).await {
                patch_messages.insert(p.index, msg);
            }
            patch_shas.insert(p.index, sha.to_string());
            patch_results.push(json!({
                "index": p.index,
                "status": "applied",
                "method": method,
                "subject": p.subject.clone()
            }));
            true
        }
        Err(e) => {
            error!("Failed to checkout commit {}: {}", sha, e);
            patch_results.push(json!({
                "index": p.index,
                "status": "error",
                "method": method,
                "subject": p.subject.clone(),
                "error": e.to_string()
            }));
            false
        }
    }
}

fn emit(progress: Option<&ProgressCallback<'_>>, event: ProgressEvent) {
    if let Some(progress) = progress {
        progress(event);
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

pub async fn print_worker_json(result: &Value) -> Result<()> {
    crate::ai::ipc_writer()
        .write_line(&serde_json::to_string(result)?)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::sync::Arc;

    #[test]
    fn design_prior_context_ignores_location_key_order() {
        use crate::prior_context::{
            PriorAttribution, PriorFindingItem, PriorItemScope, PriorVersionContext,
        };
        let context = |locations| PriorVersionContext {
            current_version: 2,
            prior_findings: vec![PriorFindingItem {
                id: "PF1".into(),
                reviewed_in_version: 1,
                scope: PriorItemScope::DirectPatchLineage,
                severity: "Low".into(),
                severity_explanation: None,
                problem: "fixture".into(),
                locations: Some(locations),
                attribution: serde_json::from_value::<PriorAttribution>(serde_json::json!({
                    "originally_raised_by":"Sashiko", "originally_raised_in_version":1,
                    "origin_kind":"sashiko_review"
                }))
                .unwrap(),
                source_message_id: None,
            }],
            ..Default::default()
        };
        let a = context(
            serde_json::from_str(r#"[{"file":"a.c","nested":{"line":1,"side":"PARENT"}}]"#)
                .unwrap(),
        );
        let b = context(
            serde_json::from_str(r#"[{"nested":{"side":"PARENT","line":1},"file":"a.c"}]"#)
                .unwrap(),
        );
        assert_eq!(
            design_prior_context(&a).unwrap(),
            design_prior_context(&b).unwrap()
        );
        assert_eq!(
            serde_json::from_str::<PriorVersionContext>(&design_prior_context(&a).unwrap())
                .unwrap(),
            a
        );
    }

    #[test]
    fn local_exec_is_offered_only_for_a_head_review_of_the_checkout_with_an_allowlist() {
        let commands = vec!["make".to_string()];
        assert!(local_exec_enabled(true, &commands, true, true));
        assert!(!local_exec_enabled(false, &commands, true, true));
        assert!(!local_exec_enabled(true, &commands, false, true));
        assert!(!local_exec_enabled(true, &commands, true, false));
        assert!(!local_exec_enabled(true, &["   ".to_string()], true, true));
        assert!(!local_exec_enabled(true, &[], true, true));
    }

    /// Callers may run a review on a multi-threaded executor, which needs
    /// the review futures to be Send. The compiler checks that when it
    /// type-checks the closures below, so they are never called.
    #[test]
    fn review_futures_are_send() {
        fn assert_send<T: Send>(_: &T) {}
        let _ = |input: ReviewInput, options: WorkerOptions, settings: &Settings| {
            assert_send(&run_worker(input, options, settings, None));
        };
        let _ = |repo: PathBuf, input: String, options: ReviewOptions, settings: &Settings| {
            assert_send(&run_git_review(repo, input, options, settings, None));
        };
        let _ = |options: WorkerOptions, settings: &Settings| {
            assert_send(&run_worker_from_stdin(options, settings));
        };
    }

    /// A provider that does nothing; the decoration tests only care about
    /// whether it was wrapped, which `Arc::ptr_eq` answers directly.
    struct StubProvider;

    #[async_trait::async_trait]
    impl crate::ai::AiProvider for StubProvider {
        async fn generate_content(
            &self,
            _request: crate::ai::AiRequest,
        ) -> Result<crate::ai::AiResponse> {
            unreachable!("decoration tests never issue a request")
        }
        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "stub".into(),
                context_window_size: 1000,
            }
        }
    }

    fn stub() -> Arc<dyn crate::ai::AiProvider> {
        Arc::new(StubProvider)
    }

    /// Fails the first call with a rate limit, then succeeds, so a test can
    /// tell whether the retry limiter was actually installed.
    struct RateLimitOnce {
        calls: std::sync::atomic::AtomicU32,
    }

    #[async_trait::async_trait]
    impl crate::ai::AiProvider for RateLimitOnce {
        async fn generate_content(
            &self,
            _request: crate::ai::AiRequest,
        ) -> Result<crate::ai::AiResponse> {
            use std::sync::atomic::Ordering;
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(crate::ai::gemini::GeminiError::QuotaExceeded(
                    std::time::Duration::from_millis(5),
                )
                .into());
            }
            Ok(crate::ai::AiResponse {
                content: Some("ok".into()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }
        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "rate-limit-once".into(),
                context_window_size: 1000,
            }
        }
    }

    fn dummy_request() -> crate::ai::AiRequest {
        crate::ai::AiRequest {
            system: None,
            messages: vec![crate::ai::AiMessage {
                role: crate::ai::AiRole::User,
                content: Some("hi".into()),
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
        }
    }

    #[tokio::test]
    async fn test_decorate_provider_retries_rate_limits_for_in_process_reviews() -> Result<()> {
        use std::sync::atomic::{AtomicU32, Ordering};
        let mut settings = Settings::new()?;
        settings.ai.log_turns = false;
        let sem = Arc::new(Semaphore::new(4));
        let quota = Arc::new(crate::ai::quota::QuotaManager::new());

        // In-process: the limiter waits out the window and retries, so the
        // caller sees a success rather than the rate-limit error.
        settings.ai.provider = "claude-cli".to_string();
        let inner = Arc::new(RateLimitOnce {
            calls: AtomicU32::new(0),
        });
        let decorated = decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &None);
        let response = decorated.generate_content(dummy_request()).await?;
        assert_eq!(response.content.as_deref(), Some("ok"));
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);

        // Daemon-spawned worker: the daemon owns the retry, so the error is
        // passed straight back instead of being retried here as well.
        settings.ai.provider = "stdio-claude".to_string();
        let inner = Arc::new(RateLimitOnce {
            calls: AtomicU32::new(0),
        });
        let decorated = decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &None);
        assert!(decorated.generate_content(dummy_request()).await.is_err());
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_decorate_provider_honours_the_retry_budget() -> Result<()> {
        use std::sync::atomic::{AtomicU32, Ordering};

        /// Stands in for a review whose deadline has already passed.
        struct Expired;
        impl crate::ai::backoff_provider::RetryBudget for Expired {
            fn credit_wait(&self, _slept: std::time::Duration) {}
            fn check(&self) -> Result<()> {
                Err(anyhow!("deadline exceeded"))
            }
        }

        let mut settings = Settings::new()?;
        settings.ai.log_turns = false;
        settings.ai.provider = "claude-cli".to_string();
        let sem = Arc::new(Semaphore::new(4));
        let quota = Arc::new(crate::ai::quota::QuotaManager::new());
        let budget: Option<Arc<dyn crate::ai::backoff_provider::RetryBudget>> =
            Some(Arc::new(Expired));

        let inner = Arc::new(RateLimitOnce {
            calls: AtomicU32::new(0),
        });
        let decorated = decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &budget);
        assert!(decorated.generate_content(dummy_request()).await.is_err());
        // The budget is consulted before the request goes out, so a review that
        // is already past its deadline stops rather than retrying through it.
        assert_eq!(inner.calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn test_merge_related_preexisting_keeps_reported_and_dismissed() {
        let review = json!({
            "related_preexisting": [{"description": "a", "report_text": "note"}],
            "related_preexisting_dismissed": [{"description": "b"}],
        });
        let (mut reported, mut dismissed) = (Vec::new(), Vec::new());
        merge_related_preexisting(&review, 2, "mm: fix", &mut reported, &mut dismissed);
        merge_related_preexisting(&json!({}), 3, "other", &mut reported, &mut dismissed);
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0]["report_text"], "note");
        assert_eq!(reported[0]["patch_index"], 2);
        assert_eq!(reported[0]["patch_subject"], "mm: fix");
        assert_eq!(dismissed.len(), 1);
        assert_eq!(dismissed[0]["description"], "b");
    }

    #[test]
    fn test_decorate_provider_log_turns_gate() -> Result<()> {
        let mut settings = Settings::new()?;
        // A stdio provider skips the limiters, isolating the logging decision.
        settings.ai.provider = "stdio-gemini".to_string();
        let sem = Arc::new(Semaphore::new(1));
        let quota = Arc::new(crate::ai::quota::QuotaManager::new());

        // Off: the provider is handed back untouched, so a review that does not
        // ask for turn logging pays nothing for it.
        settings.ai.log_turns = false;
        let inner = stub();
        assert!(Arc::ptr_eq(
            &inner,
            &decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &None)
        ));

        // On: wrapped, so the turns are logged.
        settings.ai.log_turns = true;
        let inner = stub();
        assert!(!Arc::ptr_eq(
            &inner,
            &decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &None)
        ));
        Ok(())
    }

    #[test]
    fn test_decorate_provider_skips_limiters_for_stdio_workers() -> Result<()> {
        let mut settings = Settings::new()?;
        settings.ai.log_turns = false;
        let sem = Arc::new(Semaphore::new(1));
        let quota = Arc::new(crate::ai::quota::QuotaManager::new());

        // A daemon-spawned worker is throttled by the daemon, so it must be
        // left unwrapped rather than limited twice.
        settings.ai.provider = "stdio-claude".to_string();
        let inner = stub();
        assert!(Arc::ptr_eq(
            &inner,
            &decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &None)
        ));

        // A review running in-process has nothing in front of it, so it gets
        // the limiter.
        settings.ai.provider = "claude-cli".to_string();
        let inner = stub();
        assert!(!Arc::ptr_eq(
            &inner,
            &decorate_provider(inner.clone(), &settings.ai, &sem, &quota, &None)
        ));
        Ok(())
    }

    #[test]
    fn test_worker_max_attempts_skips_inner_retries_for_stdio_workers() -> Result<()> {
        let mut settings = Settings::new()?;

        settings.ai.provider = "stdio-gemini".to_string();
        assert_eq!(worker_max_attempts(&settings.ai), 1);

        settings.ai.provider = "gemini".to_string();
        assert_eq!(worker_max_attempts(&settings.ai), 3);
        Ok(())
    }

    #[test]
    fn test_extract_inline_review_errors_when_findings_lack_inline_text() {
        let missing_inline = json!({
            "findings": [{"problem": "bug"}]
        });
        assert!(extract_inline_review(1, Some(&missing_inline)).is_err());

        let empty_inline = json!({
            "findings": [{"problem": "bug"}],
            "review_inline": "   "
        });
        assert!(extract_inline_review(1, Some(&empty_inline)).is_err());

        let valid_inline = json!({
            "findings": [{"problem": "bug"}],
            "review_inline": "> +foo();\n\nBug here."
        });
        assert_eq!(
            extract_inline_review(1, Some(&valid_inline))
                .unwrap()
                .as_deref(),
            Some("> +foo();\n\nBug here.")
        );

        let no_findings = json!({
            "findings": []
        });
        assert_eq!(extract_inline_review(1, Some(&no_findings)).unwrap(), None);
    }

    /// Counts the requests it was asked to forget.
    struct ForgetCounter {
        forgotten: Arc<std::sync::atomic::AtomicU32>,
    }

    #[async_trait::async_trait]
    impl crate::ai::AiProvider for ForgetCounter {
        async fn generate_content(
            &self,
            _request: crate::ai::AiRequest,
        ) -> Result<crate::ai::AiResponse> {
            unreachable!("this test only forgets")
        }
        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "forget-counter".into(),
                context_window_size: 1000,
            }
        }
        async fn forget(&self, _request: &crate::ai::AiRequest) {
            self.forgotten
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn test_decorated_provider_passes_forget_to_the_cache() -> Result<()> {
        // The response cache wraps BackoffProvider and ConcurrencyLimitedProvider
        // via decorate_uncached. Intermediate wrappers must forward forget down
        // so a retry does not replay a rejected answer again.
        let mut settings = Settings::new()?;
        settings.ai.provider = "gemini".to_string();
        settings.ai.log_turns = true;
        let sem = Arc::new(Semaphore::new(1));
        let quota = Arc::new(crate::ai::quota::QuotaManager::new());
        let forgotten = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let inner: Arc<dyn crate::ai::AiProvider> = Arc::new(ForgetCounter {
            forgotten: forgotten.clone(),
        });

        let decorated = decorate_provider(inner, &settings.ai, &sem, &quota, &None);
        decorated.forget(&dummy_request()).await;

        assert_eq!(
            forgotten.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "forget did not reach the innermost provider"
        );
        Ok(())
    }

    fn git(repo_path: &Path, args: &[&str]) -> Result<()> {
        let output = crate::git_cmd::in_dir(repo_path).args(args).output()?;
        if !output.status.success() {
            return Err(anyhow!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(())
    }

    async fn test_repo() -> Result<(tempfile::TempDir, PathBuf, String, String)> {
        let temp_dir = tempfile::tempdir()?;
        let repo_path = temp_dir.path().to_path_buf();

        git(&repo_path, &["init"])?;
        git(&repo_path, &["config", "user.email", "test@example.com"])?;
        git(&repo_path, &["config", "user.name", "Test User"])?;

        let file_path = repo_path.join("file.txt");
        let mut file = File::create(&file_path)?;
        writeln!(file, "Initial")?;
        git(&repo_path, &["add", "."])?;
        git(&repo_path, &["commit", "-m", "Initial"])?;
        let initial_sha = get_commit_hash(&repo_path, "HEAD").await?;

        writeln!(file, "Change")?;
        git(&repo_path, &["add", "."])?;
        git(&repo_path, &["commit", "-m", "Feature"])?;
        let feature_sha = get_commit_hash(&repo_path, "HEAD").await?;

        Ok((temp_dir, repo_path, initial_sha, feature_sha))
    }

    #[tokio::test]
    async fn test_build_review_input_from_git_single_commit() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        let (input, shas) = build_review_input_from_git(&repo_path, &feature_sha, None).await?;

        assert_eq!(shas, vec![feature_sha.clone()]);
        assert_eq!(input.id, 0);
        assert_eq!(input.patches.len(), 1);
        assert_eq!(input.patches[0].index, 1);
        assert_eq!(
            input.patches[0].commit_id.as_deref(),
            Some(feature_sha.as_str())
        );
        assert_eq!(input.patches[0].subject.as_deref(), Some("Feature"));

        Ok(())
    }

    /// Commit a change to `name` in `repo_path` and return the commit.
    async fn commit_file(repo_path: &Path, name: &str, message: &str) -> Result<String> {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(repo_path.join(name))?;
        writeln!(file, "{message}")?;
        git(repo_path, &["add", name])?;
        git(repo_path, &["commit", "--message", message])?;
        get_commit_hash(repo_path, "HEAD").await
    }

    const B4_COVER: &str = "f: add x and y\n\nThe second patch uses the helper the first adds.\n\n--- b4-submit-tracking ---\n# This section is used internally by b4 prep for tracking purposes.\n{\n  \"series\": {\"revision\": 1}\n}";

    fn review_shas(input: &ReviewInput) -> Vec<String> {
        input
            .patches
            .iter()
            .map(|p| p.commit_id.clone().unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn test_range_without_a_cover_letter_has_none() -> Result<()> {
        let (_temp, repo_path, initial_sha, feature_sha) = test_repo().await?;
        let second = commit_file(&repo_path, "file.txt", "Second").await?;
        let (input, shas) =
            build_review_input_from_git(&repo_path, &format!("{initial_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        assert_eq!(
            review_shas(&input),
            vec![feature_sha.clone(), second.clone()]
        );
        assert_eq!(shas, vec![feature_sha, second]);
        Ok(())
    }

    /// Whether the installed git can check that a merge is clean: `git
    /// merge-tree --write-tree` arrived in Git 2.38. Without it a merge is
    /// always kept as a patch, so a test expecting one to be taken out says
    /// why it skips instead of failing.
    fn merge_tree_write_tree_supported(repo_path: &Path, test: &str) -> bool {
        let supported = git(repo_path, &["merge-tree", "--write-tree", "HEAD", "HEAD"]).is_ok();
        if !supported {
            eprintln!("skipping {test}: git merge-tree --write-tree needs Git 2.38 or newer");
        }
        supported
    }

    #[tokio::test]
    async fn test_range_ending_in_a_merge_uses_its_message() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        if !merge_tree_write_tree_supported(
            &repo_path,
            "test_range_ending_in_a_merge_uses_its_message",
        ) {
            return Ok(());
        }
        git(&repo_path, &["checkout", "--quiet", "-b", "series"])?;
        let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;
        let p2 = commit_file(&repo_path, "b.txt", "f: use x").await?;
        git(&repo_path, &["checkout", "--quiet", &feature_sha])?;
        let message = "Merge branch 'series'\n\nThe second patch uses the helper the first adds.";
        git(
            &repo_path,
            &["merge", "--no-ff", "--message", message, "series"],
        )?;
        let merge = get_commit_hash(&repo_path, "HEAD").await?;

        let (input, shas) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter.as_deref(), Some(message));
        assert_eq!(review_shas(&input), vec![p1.clone(), p2.clone()]);
        assert_eq!(input.patches[0].index, 1);
        assert_eq!(input.patches[1].index, 2);
        assert!(shas.contains(&merge), "the range still reports the merge");

        // A single commit is reviewed as it is, merge or not.
        let (input, _) = build_review_input_from_git(&repo_path, &merge, None).await?;
        assert_eq!(input.cover_letter, None);
        assert_eq!(review_shas(&input), vec![merge.clone()]);
        Ok(())
    }

    #[tokio::test]
    async fn test_range_reaching_past_the_merge_base_is_not_a_series_merge() -> Result<()> {
        let (_temp, repo_path, initial_sha, feature_sha) = test_repo().await?;
        git(&repo_path, &["checkout", "--quiet", "-b", "series"])?;
        let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;
        git(&repo_path, &["checkout", "--quiet", &feature_sha])?;
        let other = commit_file(&repo_path, "c.txt", "g: unrelated").await?;
        git(
            &repo_path,
            &["merge", "--no-ff", "--message", "Merge x", "series"],
        )?;
        let merge = get_commit_hash(&repo_path, "HEAD").await?;

        // The range also holds commits of the first-parent side, so the merge
        // is not a series merge, and the range is reviewed as before.
        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{initial_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        let reviewed = review_shas(&input);
        for sha in [&feature_sha, &p1, &other, &merge] {
            assert!(reviewed.contains(sha), "{sha} was not reviewed");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_merge_that_resolved_a_conflict_is_reviewed() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        git(&repo_path, &["checkout", "--quiet", "-b", "series"])?;
        let p1 = commit_file(&repo_path, "file.txt", "Series side").await?;
        git(&repo_path, &["checkout", "--quiet", &feature_sha])?;
        let other = commit_file(&repo_path, "file.txt", "Mainline side").await?;
        // Conflicts, then is resolved by hand and committed.
        assert!(
            git(
                &repo_path,
                &["merge", "--no-ff", "--message", "Merge", "series"]
            )
            .is_err()
        );
        std::fs::write(repo_path.join("file.txt"), "Initial\nChange\nResolved\n")?;
        git(&repo_path, &["add", "file.txt"])?;
        git(&repo_path, &["commit", "--no-edit"])?;
        let merge = get_commit_hash(&repo_path, "HEAD").await?;

        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{other}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        assert_eq!(review_shas(&input), vec![p1, merge]);
        Ok(())
    }

    #[tokio::test]
    async fn test_merge_with_changes_of_its_own_is_reviewed() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        git(&repo_path, &["checkout", "--quiet", "-b", "series"])?;
        let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;
        git(&repo_path, &["checkout", "--quiet", &feature_sha])?;
        // A clean merge, with a change added before it is committed.
        git(&repo_path, &["merge", "--no-ff", "--no-commit", "series"])?;
        std::fs::write(repo_path.join("extra.txt"), "Only in the merge\n")?;
        git(&repo_path, &["add", "extra.txt"])?;
        git(&repo_path, &["commit", "--message", "Merge x"])?;
        let merge = get_commit_hash(&repo_path, "HEAD").await?;

        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        assert_eq!(review_shas(&input), vec![p1, merge]);
        Ok(())
    }

    #[tokio::test]
    async fn test_mainline_merged_into_a_topic_branch() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        git(&repo_path, &["checkout", "--quiet", "-b", "mainline"])?;
        let m1 = commit_file(&repo_path, "m.txt", "mainline change").await?;
        git(
            &repo_path,
            &["checkout", "--quiet", "-b", "topic", &feature_sha],
        )?;
        let t1 = commit_file(&repo_path, "t.txt", "topic change").await?;
        git(
            &repo_path,
            &[
                "merge",
                "--no-ff",
                "--message",
                "Merge mainline",
                "mainline",
            ],
        )?;
        let merge = get_commit_hash(&repo_path, "HEAD").await?;

        // Reviewing the topic branch reaches its own commits on the first
        // parent's side, so the merge is not taken for a series merge.
        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        let reviewed = review_shas(&input);
        for sha in [&m1, &t1, &merge] {
            assert!(reviewed.contains(sha), "{sha} was not reviewed");
        }

        if !merge_tree_write_tree_supported(&repo_path, "test_mainline_merged_into_a_topic_branch")
        {
            return Ok(());
        }
        // Only a range that starts at the topic's own tip has the shape of a
        // series merge. From the range alone that cannot be told apart from a
        // series merged into mainline, so the merge message is taken as the
        // cover letter; the merge is git's own, so no change goes unreviewed.
        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{t1}..HEAD"), None).await?;
        assert_eq!(input.cover_letter.as_deref(), Some("Merge mainline"));
        assert_eq!(review_shas(&input), vec![m1]);
        Ok(())
    }

    #[tokio::test]
    async fn test_b4_cover_commit_without_a_letter_gives_none() -> Result<()> {
        for message in [
            // A cover b4 created and nobody edited: b4 will not send it.
            "EDITME: cover title for f\n\n# Describe the purpose of this series.\n\n\
             --- b4-submit-tracking ---\n{\"series\": {\"revision\": 1}}",
            // An edited subject but nothing above the marker except comments.
            "f: add x\n\n# Lines starting with # will be removed.\n\n\
             --- b4-submit-tracking ---\n{\"series\": {\"revision\": 1}}",
        ] {
            let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
            git(
                &repo_path,
                &["commit", "--allow-empty", "--message", message],
            )?;
            let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;

            let (input, _) =
                build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None)
                    .await?;
            assert_eq!(input.cover_letter, None, "{message}");
            // The tracking commit is still not reviewed as a patch.
            assert_eq!(review_shas(&input), vec![p1], "{message}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_range_starting_with_a_b4_cover_commit_uses_it() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        git(
            &repo_path,
            &["commit", "--allow-empty", "--message", B4_COVER],
        )?;
        let cover = get_commit_hash(&repo_path, "HEAD").await?;
        let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;
        let p2 = commit_file(&repo_path, "b.txt", "f: use x").await?;

        let (input, shas) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(
            input.cover_letter.as_deref(),
            Some("The second patch uses the helper the first adds.")
        );
        assert_eq!(review_shas(&input), vec![p1, p2]);
        // The baseline is the parent of the cover commit, where the series
        // was prepared.
        assert_eq!(shas.first(), Some(&cover));
        Ok(())
    }

    #[tokio::test]
    async fn test_range_ending_with_a_b4_cover_commit_uses_it() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;
        let p2 = commit_file(&repo_path, "b.txt", "f: use x").await?;
        git(
            &repo_path,
            &["commit", "--allow-empty", "--message", B4_COVER],
        )?;

        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(
            input.cover_letter.as_deref(),
            Some("The second patch uses the helper the first adds.")
        );
        assert_eq!(review_shas(&input), vec![p1, p2]);
        Ok(())
    }

    #[tokio::test]
    async fn test_b4_marker_only_counts_in_an_empty_commit() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        // An empty commit without the marker is an ordinary commit.
        git(
            &repo_path,
            &["commit", "--allow-empty", "--message", "Empty"],
        )?;
        let empty = get_commit_hash(&repo_path, "HEAD").await?;
        let p1 = commit_file(&repo_path, "a.txt", "f: add x").await?;
        // A commit that changes something is a patch, whatever its message.
        let marked = commit_file(&repo_path, "b.txt", B4_COVER).await?;

        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        assert_eq!(review_shas(&input), vec![empty, p1, marked]);
        Ok(())
    }

    #[tokio::test]
    async fn test_a_lone_cover_commit_is_still_reviewed() -> Result<()> {
        let (_temp, repo_path, _initial_sha, feature_sha) = test_repo().await?;
        git(
            &repo_path,
            &["commit", "--allow-empty", "--message", B4_COVER],
        )?;
        let cover = get_commit_hash(&repo_path, "HEAD").await?;
        let (input, _) =
            build_review_input_from_git(&repo_path, &format!("{feature_sha}..HEAD"), None).await?;
        assert_eq!(input.cover_letter, None);
        assert_eq!(review_shas(&input), vec![cover]);
        Ok(())
    }

    #[tokio::test]
    async fn test_apply_single_patch_remote_checkout() -> Result<()> {
        let (_temp, repo_path, initial_sha, feature_sha) = test_repo().await?;
        let worktree = GitWorktree::new(&repo_path, &initial_sha, None).await?;

        let patch = PatchInput {
            index: 1,
            diff: "INVALID DIFF content that would fail git apply".to_string(),
            subject: Some("Feature".to_string()),
            author: Some("Test User <test@example.com>".to_string()),
            date: None,
            message_id: Some("some-msg-id".to_string()),
            commit_id: Some(feature_sha),
            prior_version_context: None,
        };

        let mut patch_shas = HashMap::new();
        let mut patch_shows = HashMap::new();
        let mut patch_messages = HashMap::new();
        let mut patch_results = Vec::new();

        let success = apply_single_patch(
            &worktree,
            &patch,
            &mut patch_shas,
            &mut patch_shows,
            &mut patch_messages,
            &mut patch_results,
        )
        .await;

        assert!(success);
        assert_eq!(patch_results[0]["status"], "applied");
        assert_eq!(patch_results[0]["method"], "checkout");
        assert!(std::fs::read_to_string(worktree.path.join("file.txt"))?.contains("Change"));

        Ok(())
    }

    #[tokio::test]
    async fn test_apply_single_patch_checkout_failure() -> Result<()> {
        let (_temp, repo_path, initial_sha, _feature_sha) = test_repo().await?;
        let worktree = GitWorktree::new(&repo_path, &initial_sha, None).await?;

        let patch = PatchInput {
            index: 1,
            diff: "Valid Diff content that would apply if we fell back".to_string(),
            subject: Some("Feature".to_string()),
            author: Some("Test User <test@example.com>".to_string()),
            date: None,
            message_id: Some("some-msg-id".to_string()),
            commit_id: Some("0000000000000000000000000000000000000000".to_string()),
            prior_version_context: None,
        };

        let mut patch_shas = HashMap::new();
        let mut patch_shows = HashMap::new();
        let mut patch_messages = HashMap::new();
        let mut patch_results = Vec::new();

        let success = apply_single_patch(
            &worktree,
            &patch,
            &mut patch_shas,
            &mut patch_shows,
            &mut patch_messages,
            &mut patch_results,
        )
        .await;

        assert!(!success);
        assert_eq!(patch_results[0]["status"], "error");
        assert_eq!(patch_results[0]["method"], "checkout");

        Ok(())
    }

    #[tokio::test]
    async fn test_apply_single_patch_legacy_message_id_sha() -> Result<()> {
        let (_temp, repo_path, initial_sha, feature_sha) = test_repo().await?;
        let worktree = GitWorktree::new(&repo_path, &initial_sha, None).await?;

        let patch = PatchInput {
            index: 1,
            diff: "INVALID".to_string(),
            subject: Some("Feature".to_string()),
            author: Some("Test User <test@example.com>".to_string()),
            date: None,
            message_id: Some(feature_sha),
            commit_id: None,
            prior_version_context: None,
        };

        let mut patch_shas = HashMap::new();
        let mut patch_shows = HashMap::new();
        let mut patch_messages = HashMap::new();
        let mut patch_results = Vec::new();

        let success = apply_single_patch(
            &worktree,
            &patch,
            &mut patch_shas,
            &mut patch_shows,
            &mut patch_messages,
            &mut patch_results,
        )
        .await;

        assert!(success);
        assert_eq!(patch_results[0]["status"], "applied");
        assert_eq!(patch_results[0]["method"], "checkout");
        assert!(std::fs::read_to_string(worktree.path.join("file.txt"))?.contains("Change"));

        Ok(())
    }

    #[tokio::test]
    async fn test_apply_single_patch_skip_checkout_fast_path() -> Result<()> {
        let (_temp, repo_path, initial_sha, feature_sha) = test_repo().await?;
        let worktree = GitWorktree::new_no_checkout(&repo_path, &initial_sha, None).await?;

        let patch = PatchInput {
            index: 1,
            diff: "INVALID".to_string(),
            subject: Some("Feature".to_string()),
            author: Some("Test User <test@example.com>".to_string()),
            date: None,
            message_id: Some("some-msg-id".to_string()),
            commit_id: Some(feature_sha.clone()),
            prior_version_context: None,
        };

        let mut patch_shas = HashMap::new();
        let mut patch_shows = HashMap::new();
        let mut patch_messages = HashMap::new();
        let mut patch_results = Vec::new();

        let success = apply_single_patch_with_mode(
            &worktree,
            &patch,
            true,
            &mut patch_shas,
            &mut patch_shows,
            &mut patch_messages,
            &mut patch_results,
        )
        .await;

        assert!(success);
        assert_eq!(patch_shas.get(&1), Some(&feature_sha));
        assert!(patch_shows.contains_key(&1));
        assert!(!worktree.path.join("file.txt").exists());
        worktree.remove().await?;

        Ok(())
    }

    #[test]
    fn test_series_range_in_local_review() {
        let p1 = PatchInput {
            index: 1,
            diff: "diff1".to_string(),
            subject: Some("Patch 1".to_string()),
            author: None,
            date: None,
            message_id: None,
            commit_id: Some("sha1".to_string()),
            prior_version_context: None,
        };
        let p2 = PatchInput {
            index: 2,
            diff: "diff2".to_string(),
            subject: Some("Patch 2".to_string()),
            author: None,
            date: None,
            message_id: None,
            commit_id: Some("sha2".to_string()),
            prior_version_context: None,
        };
        let all_patches = vec![p1.clone(), p2.clone()];
        let mut patch_shas = HashMap::new();
        patch_shas.insert(1, "sha1".to_string());
        patch_shas.insert(2, "sha2".to_string());

        let range_p1 = calculate_series_range(
            &all_patches,
            std::slice::from_ref(&p1),
            &patch_shas,
            "baseline_sha",
        );
        assert_eq!(range_p1, Some("baseline_sha..sha2".to_string()));

        let range_p2 = calculate_series_range(
            &all_patches,
            std::slice::from_ref(&p2),
            &patch_shas,
            "baseline_sha",
        );
        assert_eq!(range_p2, None);
    }

    #[test]
    fn test_rich_patches_and_follow_up_context_with_patch_index_filter() {
        use crate::worker::build_follow_up_series_context;

        let p1 = PatchInput {
            index: 1,
            diff: "diff1".to_string(),
            subject: Some("Patch 1".to_string()),
            author: None,
            date: None,
            message_id: None,
            commit_id: Some("sha1".to_string()),
            prior_version_context: None,
        };
        let p2 = PatchInput {
            index: 2,
            diff: "diff2".to_string(),
            subject: Some("Patch 2".to_string()),
            author: None,
            date: None,
            message_id: None,
            commit_id: Some("sha2".to_string()),
            prior_version_context: None,
        };
        let all_patches = vec![p1.clone(), p2.clone()];
        let mut patch_shas = HashMap::new();
        patch_shas.insert(1, "sha1".to_string());
        patch_shas.insert(2, "sha2".to_string());

        // When reviewing only patch 1 with index filter:
        let rich_patches: Vec<Value> = all_patches
            .iter()
            .map(|p| {
                json!({
                    "index": p.index,
                    "subject": p.subject,
                    "author": p.author,
                    "commit_id": patch_shas.get(&p.index).cloned(),
                })
            })
            .collect();

        let patchset_val = json!({
            "id": 100,
            "subject": "Series Subject",
            "patches": rich_patches,
            "patch_index": Some(1),
            "baseline": "baseline_sha"
        });

        let range = calculate_series_range(
            &all_patches,
            std::slice::from_ref(&p1),
            &patch_shas,
            "baseline_sha",
        );
        assert_eq!(range, Some("baseline_sha..sha2".to_string()));

        let context = build_follow_up_series_context(range.as_deref(), &patchset_val, "sha1");
        assert!(context.is_some());
        let ctx_str = context.unwrap();
        assert!(ctx_str.contains("Current Patch Under Review: [Patch 1 of 2] - Patch 1"));
        assert!(ctx_str.contains("Series End Commit (Final State): sha2"));
        assert!(ctx_str.contains("- [Patch 2 of 2] (commit sha2): Patch 2"));
    }

    #[test]
    fn test_inline_review_aggregation_single_and_multi_patch() {
        let mut combined_single = String::new();
        append_patch_inline_review(
            &mut combined_single,
            1,
            "[PATCH 1/1] test single",
            1,
            Some("> +int x;\n+Use unsigned int instead."),
        );
        assert_eq!(combined_single, "> +int x;\n+Use unsigned int instead.");
        assert!(!combined_single.contains("--- Patch [1]:"));

        // Clean ("No issues found.") and whitespace-only reviews are omitted.
        let mut combined_clean = String::new();
        append_patch_inline_review(&mut combined_clean, 1, "subj", 2, Some("No issues found."));
        append_patch_inline_review(&mut combined_clean, 2, "subj", 2, Some("   \n  "));
        assert!(combined_clean.is_empty());

        let mut combined_multi = String::new();
        append_patch_inline_review(
            &mut combined_multi,
            1,
            "[PATCH 1/2] test first",
            2,
            Some("  Comment on patch 1\n"),
        );
        append_patch_inline_review(
            &mut combined_multi,
            2,
            "[PATCH 2/2] test second",
            2,
            Some("Comment on patch 2"),
        );
        assert_eq!(
            combined_multi,
            "--- Patch [1]: [PATCH 1/2] test first ---\nComment on patch 1\n\n\
             --- Patch [2]: [PATCH 2/2] test second ---\nComment on patch 2"
        );
    }

    #[test]
    fn test_local_review_output_preserves_preexisting_concerns() {
        let single_map = json!({
            "version": 1,
            "project": "sashiko",
            "prompts": {"base": ["review-core.md"], "pre_screen": [], "stage_guides": {}},
            "stages": [{"name": "pre-screen", "log_start": 0, "log_end": 2}],
            "raw_concerns": [{"id": "C1"}],
            "raw_dismissed_concerns": [],
            "verification": {"findings": [], "inconclusive_concerns": [], "dismissed_concerns": []},
            "post_verification": {"findings": [], "dismissed_concerns": []},
            "threads": [{"thread_id": "T1"}],
        });
        let output = build_review_output(
            "Adds dev-queue routing heuristic.".to_string(),
            vec![json!({"problem": "new regression"})],
            vec![json!({"problem": "preexisting bug"})],
            vec![],
            vec![json!({"item_id": "PF1", "resolution": "addressed_in_vn"})],
            3,
            0,
            Some(offset_review_map_log_bounds(&single_map, 0)),
        );

        // Pre-existing candidates, summary, prior_resolutions, and review_map must be preserved so
        // daemon-spawned worker reviews store them in ai_interactions.output.
        assert_eq!(output["summary"], "Adds dev-queue routing heuristic.");
        assert_eq!(output["concerns"].as_array().unwrap().len(), 1);
        assert_eq!(output["prior_resolutions"].as_array().unwrap().len(), 1);
        assert_eq!(output["prior_resolutions"][0]["item_id"], "PF1");
        assert_eq!(output["concerns_count"], 3);
        assert_eq!(output["findings"].as_array().unwrap().len(), 1);
        assert_eq!(output["review_map"], single_map);

        let mut patches = vec![json!({"index": 1}), json!({"index": 2})];
        let adjusted = offset_review_map_log_bounds(&single_map, 4);
        attach_patch_review_map(&mut patches, 2, adjusted);
        assert_eq!(patches[1]["review_map"]["project"], "sashiko");
        assert_eq!(patches[1]["review_map"]["raw_concerns"][0]["id"], "C1");
        assert_eq!(patches[1]["review_map"]["stages"][0]["log_start"], 4);
        assert_eq!(patches[1]["review_map"]["stages"][0]["log_end"], 6);
    }

    #[test]
    fn combined_review_error_orders_patches_numerically() {
        let errors = vec![
            (10, "timed out".to_string()),
            (2, "output truncated".to_string()),
        ];
        assert_eq!(
            combined_review_error(errors),
            "patch 2: output truncated; patch 10: timed out"
        );
    }

    #[test]
    fn format_error_chain_deduplicates_nested_workflow_and_session_messages() {
        let root: anyhow::Error =
            crate::ai::gemini::GeminiError::PermissionDenied("missing key".to_string()).into();
        let session_wrapped = root.context(crate::ai::session::SessionFailure {
            message: "Permission denied: missing key".to_string(),
            history: Vec::new(),
            usage: crate::ai::AiUsage::default(),
        });
        let stage_wrapped = session_wrapped.context(
            "Stage 'pre-screen' failed after 1 turns: Permission denied: missing key".to_string(),
        );
        let wf_wrapped = stage_wrapped.context(crate::workflow::WorkflowFailure {
            message: "Stage 'pre-screen' failed after 1 turns: Permission denied: missing key"
                .to_string(),
            outcome: crate::workflow::WorkflowOutcome::default(),
        });
        assert_eq!(
            format_error_chain(&wf_wrapped),
            "Stage 'pre-screen' failed after 1 turns: Permission denied: missing key"
        );

        let distinct =
            anyhow!("Unsupported openai api: foo").context("Failed to create AI provider");
        assert_eq!(
            format_error_chain(&distinct),
            "Failed to create AI provider: Unsupported openai api: foo"
        );
    }

    #[test]
    fn patch_status_marks_only_incomplete_reviews() {
        let mut patches = vec![json!({"index": 1}), json!({"index": 2})];
        mark_patch_review_incomplete(&mut patches, 2, "output truncated");
        assert!(patches[0].get("review_status").is_none());
        assert_eq!(patches[1]["review_status"], "incomplete");
        assert_eq!(patches[1]["review_error"], "output truncated");
    }

    #[test]
    fn test_worker_progress_lines_are_what_the_cli_keys_on() {
        // sashiko-cli local strips PROGRESS_LINE_PREFIX and treats a line
        // containing " turn " as a tick to overwrite rather than print.
        let turn = progress_line(ProgressEvent::AiReviewStageTurn {
            patch_index: 2,
            stage: "security".to_string(),
            turn: 3,
            max_turns: 20,
        })
        .unwrap();
        assert_eq!(turn, "patch 2: security turn 3/20");
        assert!(turn.contains(" turn "));

        for (event, expected) in [
            (
                ProgressEvent::AiReviewStageStarted {
                    patch_index: 1,
                    stage: "locking".to_string(),
                },
                "patch 1: locking started",
            ),
            (
                ProgressEvent::AiReviewStageFinished {
                    patch_index: 1,
                    stage: "locking".to_string(),
                },
                "patch 1: locking finished",
            ),
            (
                ProgressEvent::AiReviewAttempt {
                    patch_index: 1,
                    attempt: 2,
                    max_attempts: 3,
                },
                "patch 1: retry 2/3",
            ),
            (
                ProgressEvent::AiReviewFailed { patch_index: 1 },
                "patch 1: incomplete",
            ),
        ] {
            let line = progress_line(event).unwrap();
            assert_eq!(line, expected);
            assert!(!line.contains(" turn "), "a non-tick line reads as a tick");
        }

        // A first attempt and the pre-AI events are covered by the worker's
        // log lines and print nothing here.
        assert!(
            progress_line(ProgressEvent::AiReviewAttempt {
                patch_index: 1,
                attempt: 1,
                max_attempts: 3,
            })
            .is_none()
        );
        assert!(progress_line(ProgressEvent::PatchApplied { index: 1 }).is_none());
        assert!(PROGRESS_LINE_PREFIX.ends_with(' '));
    }

    #[test]
    fn test_format_agent_review_output_clean_and_issues_and_error() {
        let clean = json!({
            "patchset_id": 0,
            "baseline": "abc1234",
            "patches": [{"index": 1, "status": "applied", "sha": "def5678", "subject": "feat: x"}],
            "review": {
                "summary": "",
                "findings": [],
                "concerns": [{"type": "Note", "description": "pre-existing", "preexisting": true}],
                "dismissed_concerns": [{"type": "Noise"}],
            },
            "inline_review": "",
            "history": [{"role": "user", "content": "huge prompt"}],
            "input_context": "Multi-stage execution completed",
            "tokens_in": 1200,
            "tokens_out": 300,
            "tokens_cached": 800
        });
        let formatted_clean = format_agent_review_output(&clean);
        assert_eq!(formatted_clean["status"], "clean");
        assert_eq!(formatted_clean["baseline"], "abc1234");
        assert_eq!(formatted_clean["findings"], json!([]));
        assert_eq!(formatted_clean["concerns"].as_array().unwrap().len(), 1);
        assert_eq!(formatted_clean["tokens_in"], 1200);
        assert_eq!(formatted_clean["tokens_out"], 300);
        assert_eq!(formatted_clean["tokens_cached"], 800);
        assert!(formatted_clean.get("history").is_none());
        assert!(formatted_clean.get("input_context").is_none());
        assert!(formatted_clean.get("inline_review").is_none());
        assert!(formatted_clean.get("dismissed_concerns").is_none());
        assert!(formatted_clean.get("error").is_none());

        let issues = json!({
            "baseline": "abc1234",
            "patches": [{"index": 1, "status": "applied", "sha": "def5678"}],
            "review": {
                "findings": [{
                    "severity": "High",
                    "problem": "missing bounds check",
                    "severity_explanation": "panics on empty slice",
                    "locations": [{"file": "src/lib.rs", "line": 42}],
                    "patch_index": 1,
                    "patch_subject": "feat: x"
                }],
                "concerns": []
            },
            "tokens_in": 100,
            "tokens_out": 50,
            "tokens_cached": 0
        });
        let formatted_issues = format_agent_review_output(&issues);
        assert_eq!(formatted_issues["status"], "issues_found");
        assert_eq!(formatted_issues["findings"].as_array().unwrap().len(), 1);
        assert_eq!(
            formatted_issues["findings"][0]["problem"],
            "missing bounds check"
        );

        let errored = json!({
            "baseline": "abc1234",
            "patches": [{"index": 1, "status": "applied", "review_status": "incomplete"}],
            "review": {"findings": [], "concerns": []},
            "partial": true,
            "error": "patch 1: timed out",
            "tokens_in": 50,
            "tokens_out": 10,
            "tokens_cached": 0
        });
        let formatted_err = format_agent_review_output(&errored);
        assert_eq!(formatted_err["status"], "error");
        assert_eq!(formatted_err["partial"], true);
        assert_eq!(formatted_err["error"], "patch 1: timed out");
    }

    #[test]
    fn test_a_review_that_lost_a_stage_is_incomplete() {
        let lost = json!({
            "review": {
                "findings": [{"problem": "missing bounds check", "severity": "High"}],
                "concerns": [],
                "failed_stages": [{
                    "stage": "execution-flow",
                    "error": "LLM output was truncated by provider (e.g. hit max tokens)",
                    "patch_index": 1,
                }],
            },
        });
        assert!(!result_has_error(&lost));
        assert!(result_is_incomplete(&lost));
        let formatted = format_agent_review_output(&lost);
        assert_eq!(formatted["status"], "incomplete");
        assert_eq!(formatted["failed_stages"][0]["stage"], "execution-flow");

        let whole = json!({"review": {"findings": [], "failed_stages": []}});
        assert!(!result_is_incomplete(&whole));
        assert!(
            format_agent_review_output(&whole)
                .get("failed_stages")
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_build_review_input_from_git_filters_b4_tracker_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();

        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test Dev"],
            vec!["config", "user.email", "dev@example.com"],
        ] {
            let status = crate::git_cmd::in_dir_async(repo)
                .args(&args)
                .status()
                .await
                .unwrap();
            assert!(status.success());
        }

        std::fs::write(repo.join("foo.c"), "int a = 1;\n").unwrap();
        crate::git_cmd::in_dir_async(repo)
            .args(["add", "foo.c"])
            .status()
            .await
            .unwrap();
        crate::git_cmd::in_dir_async(repo)
            .args(["commit", "-m", "initial"])
            .status()
            .await
            .unwrap();

        // 1. Create an edited b4 tracker commit (empty commit with --- b4-submit-tracking ---)
        let tracker_msg = "net: foo: series cover title\n\nExplain series architecture across patches.\n\nSigned-off-by: Test Dev <dev@example.com>\n\n--- b4-submit-tracking ---\n{\n  \"series\": {\n    \"revision\": 1,\n    \"change-id\": \"20261012-b4-local-1234\"\n  }\n}\n";
        crate::git_cmd::in_dir_async(repo)
            .args(["commit", "--allow-empty", "-m", tracker_msg])
            .status()
            .await
            .unwrap();

        // 2. Create a real code commit on top
        std::fs::write(repo.join("foo.c"), "int a = 2;\n").unwrap();
        crate::git_cmd::in_dir_async(repo)
            .args(["add", "foo.c"])
            .status()
            .await
            .unwrap();
        crate::git_cmd::in_dir_async(repo)
            .args(["commit", "-m", "net: foo: update value"])
            .status()
            .await
            .unwrap();

        let resolved_indices = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let resolved_clone = resolved_indices.clone();
        let cb = move |event: ProgressEvent| {
            if let ProgressEvent::ResolvedCommits { commits } = event {
                *resolved_clone.lock().unwrap() = commits.into_iter().map(|c| c.index).collect();
            }
        };
        let (review_input, shas) = build_review_input_from_git(repo, "HEAD~2..HEAD", Some(&cb))
            .await
            .unwrap();
        assert_eq!(*resolved_indices.lock().unwrap(), vec![1]);
        // Both SHAs are returned so `shas.first()^` still resolves to the parent of the tracker commit
        assert_eq!(shas.len(), 2);
        // Only the real commit is in `patches`, numbered 1
        assert_eq!(review_input.patches.len(), 1);
        assert_eq!(review_input.patches[0].index, 1);
        assert_eq!(
            review_input.patches[0].subject.as_deref(),
            Some("net: foo: update value")
        );
        // The edited tracker commit populates `subject`
        assert_eq!(review_input.subject, "net: foo: series cover title");
    }

    #[test]
    fn format_agent_review_output_includes_concise_design_assessment_and_preserves_clean_status() {
        let raw = json!({
            "baseline": "abc1234",
            "patches": [{"index": 1, "status": "present", "subject": "net: drv: add knob"}],
            "review": {
                "findings": [],
                "concerns": [],
                "design_assessment": {
                    "verdict": "concerns",
                    "verdict_reason": "Standing interface concern.",
                    "problem_statement": "When NAPI polling saturates, packets drop without tunable rx copybreak.",
                    "comparison_summary": "Ethtool tunable already exists.",
                    "concerns": [
                        {
                            "category": "interface",
                            "patch_index": 1,
                            "disposition": "stands",
                            "significance": "blocking",
                            "confidence": "high",
                            "summary": "Adds module_param instead of ethtool knob",
                            "request": "Use ethtool tunable",
                            "quote": "module_param(rx, uint, 0644);",
                            "anchors": [{"kind": "maintainer_note", "ref": "netdev.md", "quote": "no module_param"}],
                            "reasoning": "Violates subsystem interface rule"
                        }
                    ],
                    "all_candidates": [
                        {
                            "category": "necessity",
                            "disposition": "refuted",
                            "confidence": "high",
                            "summary": "Refuted candidate",
                            "request": "None",
                            "quote": "int x;",
                            "anchors": [{"kind": "file", "ref": "drv.c:1", "quote": "int x;"}],
                            "reasoning": "Refuted"
                        }
                    ],
                    "dismissed_concerns": [{"summary": "Non-issue", "reason": "Checked"}]
                }
            },
            "tokens_in": 500,
            "tokens_out": 120,
            "tokens_cached": 300
        });

        assert!(!result_has_high_or_critical_findings(&raw));
        let agent = format_agent_review_output(&raw);
        assert_eq!(agent["status"], "clean");
        let da = &agent["design_assessment"];
        assert_eq!(da["verdict"], "concerns");
        assert_eq!(da["concerns"].as_array().unwrap().len(), 1);
        assert!(da.get("all_candidates").is_none());
        assert!(da.get("dismissed_concerns").is_none());

        assert_eq!(
            combined_review_error(vec![
                (i64::MAX, "timed out".to_string()),
                (1, "truncated".to_string()),
            ]),
            "patch 1: truncated; design assessment: timed out"
        );
    }
}
