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

use clap::{Parser, Subcommand, ValueEnum};
#[cfg(feature = "server")]
use sashiko::baseline::CommitId;
#[cfg(feature = "server")]
use sashiko::db::Database;
#[cfg(feature = "server")]
use sashiko::events::{Event, MessageSource, ParsedArticle};
#[cfg(feature = "server")]
use sashiko::ingestor::Ingestor;
use sashiko::local_review::{
    ProgressEvent, ReviewOptions, WorkerOptions, format_agent_review_output, print_worker_json,
    result_failed_stages, result_has_high_or_critical_findings, result_is_incomplete,
    run_git_review, run_worker_from_stdin,
};
use sashiko::project::{ProjectId, ReviewProfile};
use sashiko::prompt_bundle;
use sashiko::related_preexisting::RelatedPreexistingMode;
#[cfg(feature = "server")]
use sashiko::reviewer::Reviewer;
use sashiko::settings::{EffortMode, Overrides, Settings};
use serde_json::Value;
use std::io::IsTerminal;
use std::io::Write;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use termcolor::{Buffer, BufferWriter, Color, ColorChoice, ColorSpec, StandardStream, WriteColor};
use tokio::signal::unix::{SignalKind, signal};
#[cfg(feature = "server")]
use tokio::sync::Semaphore;
#[cfg(feature = "server")]
use tokio::sync::mpsc;
#[cfg(feature = "server")]
use tracing::error;
use tracing::{debug, info, warn};

const DEFAULT_SETTINGS: &str = include_str!("../docs/examples/Settings.example.toml");

#[derive(Parser, Debug)]
#[command(
    author,
    about,
    long_about = None,
    version = env!("SASHIKO_VERSION_STRING")
)]
struct Cli {
    /// Number of last messages to ingest
    #[arg(long)]
    download: Option<usize>,

    /// Enable tracking of configured mailing lists
    #[arg(long)]
    track: bool,

    /// Disable non-read-only API calls (web ui should still work)
    #[arg(long)]
    no_api: bool,

    /// Disable AI interactions (ingestion only)
    #[arg(long)]
    no_ai: bool,

    /// Port to listen on (overrides settings)
    #[arg(long)]
    port: Option<u16>,

    /// Enable Sashiko debug logging (overrides settings)
    #[arg(long, global = true)]
    debug: bool,

    /// Allow non-localhost POST requests (unsafe)
    #[arg(long)]
    enable_unsafe_all_submit: bool,

    /// Debug feature: run only these analysis stages, by name
    #[arg(long, hide = true, value_delimiter = ',')]
    stages: Option<Vec<String>>,

    /// Reasoning effort mode override (low, mid, high, or dynamic) for supported models
    #[arg(long)]
    effort: Option<EffortMode>,

    /// The codebase to review (default: the configured project, else linux)
    ///
    /// Global, so it means the same thing wherever it is typed.
    #[arg(long, global = true, env = "SASHIKO_PROJECT")]
    project: Option<ReviewProfile>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a user settings file
    Init {
        /// Write settings to this path (default: ~/.config/sashiko.toml)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Overwrite an existing settings file
        #[arg(long)]
        force: bool,

        /// Print the default settings template instead of writing it
        #[arg(long)]
        print: bool,

        /// Reinstall bundled prompt files
        #[arg(long)]
        prompts: bool,
    },

    /// Build and inspect code notes (deep, verified notes about the
    /// project's source that reviews load)
    Notes {
        #[command(subcommand)]
        command: sashiko::notes::cli::NotesCommand,

        /// Prompt directory holding the project's notes profile (default:
        /// the installed prompt bundle)
        #[arg(long, global = true)]
        prompts: Option<PathBuf>,
    },

    /// Build offline external documentation and hardware specification JSON corpora
    Docs {
        #[command(subcommand)]
        command: sashiko::toolbox::spec_builder::DocsCommand,
    },

    /// Review a local commit or commit range without starting the daemon
    Review {
        /// Git commit or range, for example HEAD or HEAD~3..HEAD
        #[arg(default_value = "HEAD")]
        input: String,

        /// Baseline reference (default: parent of the first commit)
        #[arg(long)]
        baseline: Option<String>,

        /// Settings file (default: SASHIKO_CONFIG, then ./Settings.toml, then
        /// ~/.config/sashiko.toml)
        #[arg(long)]
        settings: Option<PathBuf>,

        /// Skip AI review and only validate patch extraction/application
        #[arg(long)]
        no_ai: bool,

        /// Continue an interrupted review: replay the answers it recorded
        #[arg(long)]
        resume: bool,

        /// Combine exploratory analysis stages into a single stage to reduce cost and latency
        #[arg(long)]
        cheap: bool,

        /// Run an experimental series-level design assessment alongside bug review
        #[arg(long)]
        design: bool,

        /// Allow the model to run build/compile commands in the review worktree
        /// (off by default; only for trusted local reviews)
        #[arg(long)]
        allow_local_exec: bool,

        /// Verify and report pre-existing bugs in the touched code
        #[arg(long)]
        report_preexisting: bool,

        /// Report only the few pre-existing bugs closely related to the
        /// change, after checking they are not security-sensitive and survive it
        #[arg(long, conflicts_with = "report_preexisting")]
        report_related_preexisting: bool,

        /// Lowest severity of a related pre-existing bug to report
        /// (low, medium, high, critical)
        #[arg(
            long,
            value_name = "SEVERITY",
            default_value = "high",
            requires = "report_related_preexisting"
        )]
        related_preexisting_min_severity: sashiko::db::SeverityFloor,

        /// Custom prompt to append to the review task
        #[arg(long)]
        custom_prompt: Option<String>,

        /// AI provider override
        #[arg(long)]
        ai_provider: Option<String>,

        /// AI model override
        #[arg(short = 'm', long = "model", visible_alias = "ai-model")]
        model: Option<String>,

        /// Reasoning effort mode override (low, mid, high, or dynamic) for supported models
        #[arg(long)]
        effort: Option<EffortMode>,

        /// Prompt directory
        #[arg(long)]
        prompts: Option<PathBuf>,

        /// External documentation directory, file, or indexed JSON corpus (repeatable)
        #[arg(long = "docs", value_name = "PATH")]
        docs: Vec<PathBuf>,

        /// Output format
        #[arg(long, default_value = "text")]
        format: OutputFormat,

        /// Output concise machine-friendly JSON for AI agents and skip plain-text report generation
        #[arg(long)]
        agent: bool,

        /// When to use color
        #[arg(long, default_value = "auto")]
        color: ColorMode,

        /// Run only these analysis stages, by name
        #[arg(long, hide = true, value_delimiter = ',')]
        stages: Option<Vec<String>>,
    },

    /// Internal worker mode for JSON-over-stdio review execution
    #[command(hide = true)]
    Worker {
        /// Read patchset data from JSON via stdin
        #[arg(long)]
        json: bool,

        /// Git revision to use as baseline
        #[arg(long)]
        baseline: Option<String>,

        /// Path to the git repository. Overrides settings.
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Parent directory for creating worktrees
        #[arg(long)]
        worktree_dir: Option<PathBuf>,

        /// Prompt directory
        #[arg(long)]
        prompts: Option<PathBuf>,

        /// External documentation directory, file, or indexed JSON corpus (repeatable)
        #[arg(long = "docs", value_name = "PATH")]
        docs: Vec<PathBuf>,

        /// Drop file-sourced `[[review.docs]]` entries (set by parent when
        /// settings came from a repo-local checkout; env and `--docs` survive)
        #[arg(long, hide = true)]
        ignore_file_docs: bool,

        /// Set exclusively by the daemon `Reviewer` so workers may keep the
        /// daemon's working-directory `Settings.toml` `[[review.docs]]` while
        /// still rejecting any settings file located inside `--repo`
        #[arg(long, hide = true, conflicts_with = "ignore_file_docs")]
        trust_daemon_file_docs: bool,

        /// Review only this patch index
        #[arg(long)]
        review_patch_index: Option<i64>,

        /// Review this commit directly without applying patches
        #[arg(long)]
        review_commit: Option<String>,

        /// Skip AI review but still validate patch application
        #[arg(long)]
        no_ai: bool,

        /// Reuse an existing worktree path
        #[arg(long)]
        reuse_worktree: Option<PathBuf>,

        /// AI provider override
        #[arg(long)]
        ai_provider: Option<String>,

        /// AI model override
        #[arg(short = 'm', long = "model", visible_alias = "ai-model")]
        model: Option<String>,

        /// Reasoning effort mode override (low, mid, high, or dynamic) for supported models
        #[arg(long)]
        effort: Option<EffortMode>,

        /// Custom prompt to append to the review task
        #[arg(long)]
        custom_prompt: Option<String>,

        /// Run only these analysis stages, by name
        #[arg(long, hide = true, value_delimiter = ',')]
        stages: Option<Vec<String>>,

        /// Combine exploratory analysis stages into a single stage
        #[arg(long, hide = true)]
        cheap: bool,

        /// Agent mode: skip plain-text report generation
        #[arg(long, hide = true)]
        agent: bool,

        /// Include pre-existing bugs in verification and report generation
        #[arg(long, hide = true)]
        report_preexisting: bool,

        /// Look for related pre-existing bugs at or above this severity
        #[arg(long, hide = true, conflicts_with = "report_preexisting")]
        related_preexisting_min_severity: Option<sashiko::db::SeverityFloor>,
    },

    /// Clone or refresh the tree the daemon reviews
    Repo {
        #[command(subcommand)]
        command: RepoCommand,
    },

    /// Run a benchmark suite against an isolated per-run database
    Benchmark {
        /// Benchmark JSON file path (positional or via --file)
        #[arg(value_name = "FILE", required_unless_present = "file_flag")]
        file: Option<PathBuf>,

        /// Benchmark JSON file path (backwards-compatible flag)
        #[arg(
            short = 'f',
            long = "file",
            value_name = "FILE",
            conflicts_with = "file"
        )]
        file_flag: Option<PathBuf>,

        /// Override the target git repository path or URL
        #[arg(short = 'r', long)]
        repo: Option<String>,

        /// Explicit database path to create or re-analyze
        #[arg(long)]
        db: Option<PathBuf>,

        /// Base directory for benchmark runs (default: benchmarks/runs)
        #[arg(long, default_value = "benchmarks/runs")]
        output_dir: PathBuf,

        /// Skip ingestion and reviews; re-evaluate an existing benchmark database
        #[arg(long)]
        analyze_only: bool,

        /// Override review and judge concurrency
        #[arg(long)]
        concurrency: Option<usize>,

        /// AI provider override
        #[arg(long)]
        ai_provider: Option<String>,

        /// Reasoning effort mode override (low, mid, high, or dynamic) for supported models
        #[arg(long)]
        effort: Option<EffortMode>,

        /// Include pre-existing bugs in verification and report generation
        #[arg(long)]
        report_preexisting: bool,

        /// Settings file (default: SASHIKO_CONFIG, then ./Settings.toml, then
        /// ~/.config/sashiko.toml)
        #[arg(long)]
        settings: Option<PathBuf>,

        /// Prompt directory
        #[arg(long)]
        prompts: Option<PathBuf>,

        /// External documentation directory, file, or indexed JSON corpus (repeatable)
        #[arg(long = "docs", value_name = "PATH")]
        docs: Vec<PathBuf>,

        /// Output format
        #[arg(long, default_value = "text")]
        format: OutputFormat,

        /// When to use color
        #[arg(long, default_value = "auto")]
        color: ColorMode,
    },

    /// Actively scan Linux kernel source files or directories for serious defects
    Scan {
        /// Repository-relative file or directory paths to scan
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Git revision to scan (defaults to mainline or HEAD)
        #[arg(long = "ref", alias = "rev")]
        git_ref: Option<String>,

        /// Path to the git repository (defaults to current git toplevel or Settings.toml)
        #[arg(short, long)]
        repo: Option<PathBuf>,

        /// Path to settings file
        #[arg(long)]
        settings: Option<PathBuf>,

        /// Maximum number of chunks to scan concurrently
        #[arg(long, default_value_t = 4)]
        concurrency: usize,

        /// Maximum number of source files to expand (safety cap)
        #[arg(long, default_value_t = 200)]
        max_files: usize,

        /// Maximum number of source chunks to scan
        #[arg(long)]
        max_chunks: Option<usize>,

        /// Exclude files matching substring/prefix pattern (may be repeated)
        #[arg(long)]
        exclude: Vec<String>,

        /// Lowest severity of a verified bug to report (low, medium, high, critical)
        #[arg(long, value_name = "SEVERITY", default_value = "medium")]
        min_severity: sashiko::db::SeverityFloor,

        /// Submit verified findings at or above --min-severity to the bug repository for deduplication
        #[arg(long)]
        submit_bugs: bool,

        /// Custom prompt instructions appended to the scan workflow
        #[arg(long)]
        custom_prompt: Option<String>,

        /// AI provider override
        #[arg(long)]
        ai_provider: Option<String>,

        /// AI model override
        #[arg(short = 'm', long = "model", visible_alias = "ai-model")]
        model: Option<String>,

        /// Reasoning effort mode override (low, mid, high, or dynamic) for supported models
        #[arg(long)]
        effort: Option<EffortMode>,

        /// Prompt directory
        #[arg(long)]
        prompts: Option<PathBuf>,

        /// External documentation directory, file, or indexed JSON corpus (repeatable)
        #[arg(long = "docs", value_name = "PATH")]
        docs: Vec<PathBuf>,

        /// Output format
        #[arg(long, default_value = "text")]
        format: OutputFormat,

        /// When to use color
        #[arg(long, default_value = "auto")]
        color: ColorMode,

        /// Run only these specialist analysis stages, by name
        #[arg(long, hide = true, value_delimiter = ',')]
        stages: Option<Vec<String>>,
    },

    /// Offline maintenance and security evaluation for the bugs database
    Bugs {
        #[command(subcommand)]
        command: BugsMainCommand,
    },
}

#[derive(Subcommand, Debug)]
enum BugsMainCommand {
    /// Evaluate canonical bugs for security importance and CVSS v4.0 scores
    EvaluateSecurity {
        /// Evaluate a single bug by public <project>-<uuid> identifier (or numeric ID)
        #[arg(long)]
        bug: Option<String>,

        /// Maximum number of bugs to evaluate in batch mode
        #[arg(long, default_value_t = 50, conflicts_with_all = ["bug", "all"])]
        limit: usize,

        /// Evaluate all eligible bugs in the database
        #[arg(long, conflicts_with = "bug")]
        all: bool,

        /// Re-evaluate bugs that already have a security score
        #[arg(long, conflicts_with = "bug")]
        re_evaluate: bool,

        /// Override concurrent security evaluation workers
        #[arg(long)]
        concurrency: Option<usize>,

        /// Explicit database path override (defaults to [database] url in Settings.toml)
        #[arg(long)]
        db: Option<PathBuf>,

        /// Override the target git repository path
        #[arg(short = 'r', long)]
        repo: Option<PathBuf>,

        /// Path to settings file
        #[arg(long)]
        settings: Option<PathBuf>,

        /// AI provider override
        #[arg(long)]
        ai_provider: Option<String>,

        /// AI model override
        #[arg(short = 'm', long = "model", visible_alias = "ai-model")]
        model: Option<String>,

        /// Reasoning effort mode override (low, mid, high, or dynamic)
        #[arg(long)]
        effort: Option<EffortMode>,

        /// Output format
        #[arg(long, default_value = "text")]
        format: OutputFormat,
    },
}

#[derive(Subcommand, Debug)]
enum RepoCommand {
    /// Clone the project's tree if it is missing, otherwise fetch its upstream
    Sync {
        /// Directory of the tree (default: [git] repository_path, else
        /// third_party/<project>)
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

#[cfg(feature = "server")]
const PARSER_VERSION: i32 = 2;

/// What this command line says about settings the file also carries.
///
/// The flags a command has are listed here once, and only where that command
/// has them: the daemon's are top-level, a review's and a worker's belong to
/// their subcommand.
fn cli_overrides(cli: &Cli) -> Overrides {
    let path_string = |path: &Path| path.to_string_lossy().into_owned();
    match &cli.command {
        Some(Commands::Review {
            no_ai,
            resume,
            cheap,
            design,
            allow_local_exec,
            ai_provider,
            model,
            effort,
            stages,
            docs,
            ..
        }) => Overrides {
            no_ai: *no_ai,
            resume: *resume,
            cheap: *cheap,
            design: *design,
            allow_local_exec: *allow_local_exec,
            ai_provider: ai_provider.clone(),
            ai_model: model.clone(),
            effort: effort.or(cli.effort),
            stages: stages.clone(),
            docs: docs.iter().map(|p| path_string(p)).collect(),
            ..Default::default()
        },
        Some(Commands::Scan {
            repo,
            ai_provider,
            model,
            effort,
            stages,
            docs,
            ..
        }) => Overrides {
            repository_path: repo.as_deref().map(path_string),
            ai_provider: ai_provider.clone(),
            ai_model: model.clone(),
            effort: effort.or(cli.effort),
            stages: stages.clone(),
            docs: docs.iter().map(|p| path_string(p)).collect(),
            ..Default::default()
        },
        Some(Commands::Worker {
            repo,
            worktree_dir,
            no_ai,
            cheap,
            ai_provider,
            model,
            effort,
            stages,
            docs,
            ..
        }) => Overrides {
            repository_path: repo.as_deref().map(path_string),
            worktree_dir: worktree_dir.as_deref().map(path_string),
            no_ai: *no_ai,
            cheap: *cheap,
            ai_provider: ai_provider.clone(),
            ai_model: model.clone(),
            effort: effort.or(cli.effort),
            stages: stages.clone(),
            docs: docs.iter().map(|p| path_string(p)).collect(),
            ..Default::default()
        },
        Some(Commands::Benchmark {
            ai_provider,
            effort,
            docs,
            ..
        }) => Overrides {
            ai_provider: ai_provider.clone(),
            effort: effort.or(cli.effort),
            docs: docs.iter().map(|p| path_string(p)).collect(),
            ..Default::default()
        },
        Some(Commands::Bugs {
            command:
                BugsMainCommand::EvaluateSecurity {
                    repo,
                    ai_provider,
                    model,
                    effort,
                    ..
                },
        }) => Overrides {
            repository_path: repo.as_deref().map(path_string),
            ai_provider: ai_provider.clone(),
            ai_model: model.clone(),
            effort: effort.or(cli.effort),
            ..Default::default()
        },
        None => Overrides {
            no_ai: cli.no_ai,
            effort: cli.effort,
            stages: cli.stages.clone(),
            read_only: cli.no_api,
            port: cli.port,
            ..Default::default()
        },
        // Reads no settings, so the top-level flags typed before it mean
        // nothing to it.
        Some(Commands::Init { .. }) => Overrides::default(),
        // Planning reads no settings either.
        Some(Commands::Notes { .. }) => Overrides::default(),
        // Offline corpus building reads no settings.
        Some(Commands::Docs { .. }) => Overrides::default(),
        // Reads only the repository path, which no flag here shadows.
        Some(Commands::Repo { .. }) => Overrides::default(),
    }
}

/// Ends a worker that failed, reporting why on stdout, where the daemon reads
/// a worker's result whether it succeeded or not.
async fn exit_worker_with_error(error: String) -> ! {
    let _ = publish_worker_json(serde_json::json!({
        "patchset_id": 0,
        "error": error
    }))
    .await;
    exit_dropping_sessions(1).await;
}

/// Formats a top-level CLI error chain using `Display` instead of `Debug`,
/// avoiding quoted string literals and deduplicating nested causes.
fn format_cli_error(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(cause) = current {
        let msg = cause.to_string();
        let trimmed = msg.trim();
        if !trimmed.is_empty() && parts.last().is_none_or(|prev| !prev.contains(trimmed)) {
            parts.push(trimmed.to_string());
        }
        current = cause.source();
    }
    parts.join(": ")
}

fn format_settings_load_error(settings_path: &Path, err: &config::ConfigError) -> String {
    let err_str = err.to_string();
    let base = format!(
        "Failed to load settings from {}: {}",
        settings_path.display(),
        err_str
    );
    if settings_path == Settings::user_config_path() && err_str.contains("unknown field") {
        format!(
            "{base}\nHint: run 'sashiko init --force' to regenerate {} for this version of sashiko, or remove the unknown field.",
            settings_path.display()
        )
    } else {
        base
    }
}

#[cfg(feature = "server")]
fn format_daemon_startup_error(settings_path: &Path, reason: &str) -> String {
    let base = format!(
        "Refusing to start daemon (settings from {}): {reason}",
        settings_path.display()
    );
    if reason.starts_with("[database] url must be set") {
        format!(
            "{base}\nHint: bare 'sashiko' starts the server daemon. To review commits in the current repository, run 'sashiko review' (or see 'sashiko --help')."
        )
    } else {
        base
    }
}

fn benchmark_target_repo_for_docs(
    repo: Option<&str>,
    configured_repo: Option<&str>,
) -> Option<PathBuf> {
    repo.filter(|r| !r.trim().is_empty() && Path::new(r).exists())
        .map(PathBuf::from)
        .or_else(|| {
            configured_repo.and_then(|raw| {
                let p = raw.trim();
                (!p.is_empty() && Path::new(p).exists()).then(|| PathBuf::from(p))
            })
        })
}

fn target_repo_for_docs_in(
    command: &Commands,
    configured_repo: Option<&str>,
    cwd_git_toplevel: Option<&Path>,
) -> Option<PathBuf> {
    let existing_configured = || {
        configured_repo.and_then(|raw| {
            let p = raw.trim();
            (!p.is_empty() && Path::new(p).exists()).then(|| PathBuf::from(p))
        })
    };
    match command {
        Commands::Scan { repo, .. } => repo
            .clone()
            .or_else(|| cwd_git_toplevel.map(Path::to_path_buf))
            .or_else(existing_configured),
        Commands::Worker { repo, .. } => repo.clone().or_else(existing_configured),
        Commands::Benchmark { repo, .. } => {
            benchmark_target_repo_for_docs(repo.as_deref(), configured_repo)
        }
        _ => None,
    }
}

/// Decides whether file-sourced `[[review.docs]]` entries loaded from
/// `settings_path` must be stripped as untrusted repo-local config for
/// `command` invoked from `cwd`.
fn should_strip_repo_local_docs_in(
    command: &Commands,
    settings_path: &Path,
    configured_repo: Option<&str>,
    cwd: &Path,
    cwd_git_toplevel: Option<&Path>,
) -> bool {
    let target_repo = target_repo_for_docs_in(command, configured_repo, cwd_git_toplevel);
    match command {
        Commands::Review { .. } => {
            Settings::resolved_in_target_repo_in(Some(settings_path), cwd, cwd)
        }
        Commands::Scan { .. } | Commands::Benchmark { .. } => {
            Settings::resolved_repo_local_for_target_in(
                Some(settings_path),
                target_repo.as_deref(),
                cwd,
            )
        }
        Commands::Worker {
            ignore_file_docs,
            trust_daemon_file_docs,
            reuse_worktree,
            ..
        } => {
            if *ignore_file_docs {
                true
            } else if *trust_daemon_file_docs {
                target_repo.as_deref().is_none_or(|r| {
                    Settings::resolved_in_target_repo_in(Some(settings_path), r, cwd)
                }) || reuse_worktree.as_deref().is_some_and(|wt| {
                    Settings::resolved_in_target_repo_in(Some(settings_path), wt, cwd)
                })
            } else {
                Settings::resolved_repo_local_for_target_in(
                    Some(settings_path),
                    target_repo.as_deref(),
                    cwd,
                ) || reuse_worktree.as_deref().is_some_and(|wt| {
                    Settings::resolved_in_target_repo_in(Some(settings_path), wt, cwd)
                })
            }
        }
        _ => false,
    }
}

fn should_suppress_worker_docs_warn(command: Option<&Commands>) -> bool {
    matches!(
        command,
        Some(Commands::Worker {
            ignore_file_docs: true,
            ..
        })
    )
}

#[derive(Clone)]
struct Interrupt {
    code: i32,
    display: Option<Arc<std::sync::Mutex<ProgressState>>>,
}

impl Interrupt {
    fn finish_display(&self) {
        if let Some(state) = &self.display {
            finish_progress(&mut state.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }
}

static INTERRUPT: std::sync::LazyLock<tokio::sync::watch::Sender<Option<Interrupt>>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(None));
static STDOUT_PUBLICATION: std::sync::LazyLock<
    std::sync::Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

// Keep report formatting and writing off the foreground task so a blocked
// consumer cannot prevent the first signal from initiating shutdown.
async fn publish_stdout(
    write: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<()> {
    let (finished_tx, finished_rx) = tokio::sync::watch::channel(false);
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    {
        let mut publication = STDOUT_PUBLICATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if INTERRUPT.borrow().is_some() {
            return Ok(());
        }
        anyhow::ensure!(
            publication.as_ref().is_none_or(|current| *current.borrow()),
            "another stdout publication is still running"
        );
        *publication = Some(finished_rx);
        tokio::task::spawn_blocking(move || {
            // Color resets may follow the last newline. Process exit does
            // not run the usual stdout cleanup, and a flush can block too.
            let result = write().and_then(|()| Ok(std::io::stdout().flush()?));
            finished_tx.send_replace(true);
            let _ = result_tx.send(result);
        });
    }
    result_rx.await??;
    Ok(())
}

async fn drain_stdout_publication() {
    let mut publication = STDOUT_PUBLICATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(ref mut finished) = publication
        && !*finished.borrow_and_update()
        && tokio::time::timeout(std::time::Duration::from_secs(2), finished.changed())
            .await
            .is_err()
    {
        warn!("Timed out waiting for stdout publication to finish");
    }
}

fn print_json_report(value: &impl serde::Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    writeln!(std::io::stdout().lock(), "{text}")?;
    Ok(())
}

async fn publish_worker_json(value: serde_json::Value) -> anyhow::Result<()> {
    // Final output must share the async IPC writer with lifecycle frames.
    let runtime = tokio::runtime::Handle::current();
    publish_stdout(move || runtime.block_on(print_worker_json(&value))).await
}

async fn publish_text(text: String) -> anyhow::Result<()> {
    publish_stdout(move || Ok(std::io::stdout().lock().write_all(text.as_bytes())?)).await
}

#[tokio::main]
async fn main() -> ! {
    let mut interrupt = INTERRUPT.subscribe();
    // Drop the foreground command before STOP wakes its providers.
    // It cannot print a cancelled result or start another batch iteration
    // while the independent turn tasks drain.
    let result = tokio::select! {
        biased;
        _ = interrupt.changed() => None,
        result = try_main() => Some(result),
    };
    let signal = interrupt.borrow().clone();
    if let Some(signal) = signal {
        exit_dropping_sessions(signal.code).await;
    }
    if let Some(Err(err)) = result {
        let _ = writeln!(
            std::io::stderr(),
            "Error: {}",
            format_cli_error(err.as_ref())
        );
        exit_dropping_sessions(1).await;
    }
    // Returning drops the Tokio runtime, which waits indefinitely for
    // blocking tasks even after their cleanup deadlines have elapsed.
    exit_dropping_sessions(0).await
}

async fn shutdown_cli() {
    #[cfg(feature = "server")]
    sashiko::worker::review_jobs::shutdown().await;
    shutdown_providers().await;
    drain_stdout_publication().await;
    // A command can skip publication and reach its own exit path in the
    // same poll in which the signal arrives. Honor it on every exit path.
    let pending = INTERRUPT.borrow().clone();
    if let Some(signal) = pending {
        let code = signal.code;
        finish_blocking(move || signal.finish_display()).await;
        std::process::exit(code);
    }
}

// A paused terminal or a slow filesystem must not keep the runtime
// from processing a second signal while shutdown is in progress.
async fn finish_blocking(task: impl FnOnce() + Send + 'static) {
    finish_cleanup(tokio::task::spawn_blocking(task)).await;
}

async fn finish_cleanup(task: impl Future) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .is_ok()
}

async fn shutdown_providers() {
    // Stop daemon discovery before sweeping the process groups. Other
    // patches can still be starting while a turn waits for its interrupt.
    sashiko::ai::codex_cli::shutdown().await;
    sashiko::ai::cli_common::shutdown_live_groups();
    finish_blocking(sashiko::toolbox::tla::cleanup_live_tempdirs).await;
    // A stuck child or workspace removal must not prevent later cleanup.
    if !finish_cleanup(sashiko::ai::acp::shutdown()).await {
        warn!("Timed out waiting for ACP shutdown");
    }
    // A provider dropped on the way out leaves its removals queued on the
    // blocking pool, which the runtime may shut down before running them
    finish_blocking(sashiko::ai::claude_cli::remove_session_files).await;
}

/// Whether an operator opted into a checkout-supplied Codex route list via an
/// environment variable. A blank value does not count: the `config` layer
/// drops it, so treating it as set would silently keep a repo-local list.
fn codex_env_opt_in(value: Option<String>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

// A checkout cannot opt into starting a daemon that outlives the command,
// even when the file omits the Codex table or a flag selects the provider.
fn restrict_codex_start(settings: &mut Settings, env_start: bool) {
    if env_start {
        return;
    }
    let config = settings
        .ai
        .codex_cli
        .get_or_insert_with(|| sashiko::settings::CodexCliSettings {
            auto_start: true,
            effort: None,
            cyber_access_program: Default::default(),
            fallbacks: Vec::new(),
            model_overrides: Vec::new(),
        });
    if config.auto_start {
        config.auto_start = false;
        warn!(
            "disabling Codex daemon auto-start for checkout settings or an unresolved repository; use external settings or set SASHIKO__AI__CODEX_CLI__AUTO_START=true"
        );
    }
}

fn configured_repository(settings: &Settings) -> Option<PathBuf> {
    (!settings.git.repository_path.trim().is_empty())
        .then(|| PathBuf::from(&settings.git.repository_path))
}

fn restrict_checkout_agy(settings: &mut Settings, env_override: bool) {
    if !env_override
        && let Some(config) = settings.ai.agy_acp.as_mut()
        && config.binary != "agy"
    {
        config.binary = "agy".into();
        warn!("ignoring checkout-supplied Antigravity binary; configure it outside the checkout");
    }
}

/// Check every checkout that can supply executable provider settings.
/// A daemon's stdio worker leaves provider configuration to its parent.
fn uses_checkout_codex_settings(
    command: &Commands,
    path: &Path,
    settings: &Settings,
    cwd: &Path,
) -> bool {
    if !settings.ai.provider.eq_ignore_ascii_case("codex-cli")
        && !settings.ai.provider.eq_ignore_ascii_case("agy-acp")
    {
        return false;
    }
    let in_repository = |repo: &Path| Settings::resolved_in_target_repo(Some(path), repo);
    let in_worktree = |dir: &Path| Settings::config_in_worktree(path, dir);
    let in_target = match command {
        Commands::Init { .. } | Commands::Docs { .. } | Commands::Repo { .. } => return false,
        // The required target check includes its enclosing worktree.
        Commands::Review { .. } | Commands::Notes { .. } => return in_repository(cwd),
        Commands::Scan { repo, .. } => scan_repository(repo.as_deref(), settings)
            .as_deref()
            .is_some_and(in_repository),
        Commands::Worker { reuse_worktree, .. } => {
            // The worker resolves the baseline in the repository but may
            // run the review in a separate, already populated worktree.
            reuse_worktree.as_deref().is_some_and(in_repository)
                || configured_repository(settings)
                    .as_deref()
                    .is_some_and(in_repository)
        }
        // Match configure_benchmark_settings: analysis ignores --repo, and
        // a remote URL does not override the local repository path.
        Commands::Benchmark {
            repo,
            analyze_only: false,
            ..
        } => repo
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .or_else(|| configured_repository(settings))
            .as_deref()
            .is_none_or(in_repository),
        // Database-only commands do not require a local repository.
        Commands::Benchmark { .. } | Commands::Bugs { .. } => configured_repository(settings)
            .as_deref()
            .is_some_and(in_worktree),
    };
    // Settings.toml is discovered in the invocation directory regardless
    // of which target the file or --repo selects.
    in_target || in_worktree(cwd)
}

async fn try_main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse command line arguments
    let cli = Cli::parse();

    // This process's only read of the settings file: every command works from
    // what comes back, and nothing below reads it again. A subcommand that names
    // a file is honored here, before dispatch, so the log level comes from the
    // same file the command works from. A failure is not fatal yet, because most
    // commands only talk to a running server and need no settings file at all.
    let named_settings = match &cli.command {
        Some(Commands::Review { settings, .. })
        | Some(Commands::Benchmark { settings, .. })
        | Some(Commands::Scan { settings, .. })
        | Some(Commands::Bugs {
            command: BugsMainCommand::EvaluateSecurity { settings, .. },
        }) => settings.clone(),
        _ => None,
    };
    let settings_path = Settings::resolve_path(named_settings.as_deref());
    let mut settings_result = Settings::load(Some(&settings_path));

    // Determine log level
    let log_kind = match &cli.command {
        Some(
            Commands::Review { .. }
            | Commands::Notes { .. }
            | Commands::Docs { .. }
            | Commands::Scan { .. }
            | Commands::Bugs { .. },
        ) => sashiko::logging::LogCommandKind::InteractiveCli,
        Some(Commands::Repo { .. }) => sashiko::logging::LogCommandKind::RepoSync,
        Some(Commands::Worker { .. }) => sashiko::logging::LogCommandKind::Worker,
        _ => sashiko::logging::LogCommandKind::Daemon,
    };
    let configured_level = settings_result.as_ref().ok().map(|s| s.log_level.as_str());
    let fallback_spec =
        sashiko::logging::resolve_log_filter_spec(cli.debug, log_kind, configured_level);
    let rust_log_env = std::env::var("RUST_LOG").ok();
    let (env_filter, filter_warning) =
        sashiko::logging::build_env_filter(rust_log_env.as_deref(), &fallback_spec);

    // Determine formatting features independently
    let plain_logs = std::env::var("SASHIKO_LOG_PLAIN").is_ok();
    let level_only_logs = std::env::var("SASHIKO_LOG_LEVEL_ONLY").is_ok();
    let use_ansi = std::env::var("NO_COLOR").is_err() && std::io::stderr().is_terminal();

    sashiko::logging::init_subscriber(env_filter, plain_logs, level_only_logs, use_ansi);

    if let Some(warning) = filter_warning {
        warn!("{warning}");
    }

    if cli.debug {
        debug!("Debug logging enabled");
    }

    // The command line's say over the file, merged once, here, where both are
    // known: the flags were parsed a few lines up and the file has just been
    // read. Nothing dispatched below sees two sources. Only the daemon reports
    // what changed, as it always has.
    // A Settings.toml auto-discovered from the reviewed repository is not a
    // trustworthy source for local_exec or review.docs: an untrusted checkout
    // could enable local_exec with a malicious allowlist, or point
    // [[review.docs]] at local files or prompt-injection payloads. Honour them
    // only from an out-of-tree --settings / SASHIKO_CONFIG / user config (or
    // SASHIKO__REVIEW__DOCS__* env vars / --docs CLI flags). Strip the
    // repo-local fields before layering CLI overrides, and only warn when the
    // file actually set them.
    if matches!(cli.command, Some(Commands::Review { .. }))
        && Settings::resolved_repo_local(Some(&settings_path))
        && let Ok(settings) = settings_result.as_mut()
    {
        let had_local_exec = settings.review.local_exec;
        let had_commands = !settings.review.local_exec_commands.is_empty();
        let env_local_exec = std::env::var("SASHIKO__REVIEW__LOCAL_EXEC").is_ok();
        settings.strip_untrusted_local_exec(env_local_exec);
        if (had_local_exec && !env_local_exec) || had_commands {
            tracing::warn!(
                "ignoring [review] local_exec from a settings file inside the checkout; pass --settings <abs-path-outside-checkout> or set SASHIKO_CONFIG to one to enable it"
            );
        }
    }

    let strip_repo_local_docs = match &cli.command {
        Some(command) => {
            let cwd_git_top = matches!(command, Commands::Scan { repo: None, .. })
                .then(|| current_git_toplevel().ok())
                .flatten();
            let configured_repo = settings_result
                .as_ref()
                .ok()
                .map(|s| s.git.repository_path.as_str());
            should_strip_repo_local_docs_in(
                command,
                &settings_path,
                configured_repo,
                Path::new("."),
                cwd_git_top.as_deref(),
            )
        }
        None => false,
    };
    let suppress_worker_warn = should_suppress_worker_docs_warn(cli.command.as_ref());
    if strip_repo_local_docs && let Ok(settings) = settings_result.as_mut() {
        let stripped = settings.strip_untrusted_docs(Settings::env_review_docs());
        if stripped && !suppress_worker_warn {
            tracing::warn!(
                "ignoring [[review.docs]] from a settings file inside the checkout; pass --settings <abs-path-outside-checkout>, set SASHIKO_CONFIG or SASHIKO__REVIEW__DOCS__*, or pass --docs <PATH> to enable it"
            );
        }
        if settings.strip_untrusted_tla(Settings::env_review_tla()) && !suppress_worker_warn {
            tracing::warn!(
                "ignoring [review.tla] from a settings file inside the checkout; pass --settings <abs-path-outside-checkout>, set SASHIKO_CONFIG, or set SASHIKO__REVIEW__TLA__* to enable it"
            );
        }
    }

    let overridden = match settings_result.as_mut() {
        Ok(settings) => {
            if !matches!(
                cli.command,
                Some(Commands::Init { .. } | Commands::Worker { .. })
            ) {
                for warning in settings.deprecated_setting_warnings() {
                    tracing::warn!("{} (in {})", warning, settings_path.display());
                }
            }
            let overridden = settings.apply_overrides(cli_overrides(&cli));
            if let Some(command) = &cli.command
                && uses_checkout_codex_settings(command, &settings_path, settings, Path::new("."))
            {
                if settings.ai.provider.eq_ignore_ascii_case("codex-cli") {
                    restrict_codex_start(
                        settings,
                        std::env::var("SASHIKO__AI__CODEX_CLI__AUTO_START").is_ok(),
                    );
                    let env_fallbacks =
                        codex_env_opt_in(std::env::var("SASHIKO__AI__CODEX_CLI__FALLBACKS").ok());
                    let env_model_overrides = codex_env_opt_in(
                        std::env::var("SASHIKO__AI__CODEX_CLI__MODEL_OVERRIDES").ok(),
                    );
                    if settings.strip_untrusted_codex_routes(env_fallbacks, env_model_overrides) {
                        warn!(
                            "ignoring checkout-supplied Codex fallbacks and/or model overrides; configure them outside the invocation, target and reused worktrees or in SASHIKO__AI__CODEX_CLI__FALLBACKS / SASHIKO__AI__CODEX_CLI__MODEL_OVERRIDES"
                        );
                    }
                }
                restrict_checkout_agy(
                    settings,
                    std::env::var("SASHIKO__AI__AGY_ACP__BINARY").is_ok(),
                );
            }
            overridden
        }
        Err(_) => Vec::new(),
    };

    if let Some(command) = &cli.command {
        match command {
            Commands::Init {
                path,
                force,
                print,
                prompts,
            } => {
                handle_init_command(path.clone(), *force, *print, *prompts)?;
                return Ok(());
            }
            Commands::Docs { command } => {
                sashiko::toolbox::spec_builder::run(command).await?;
                return Ok(());
            }
            _ => {}
        }
    }

    let profile = effective_project(
        cli.project,
        settings_result.as_ref().ok().and_then(|s| s.project.kind),
    )?;
    if let Some(Commands::Review {
        input,
        baseline,
        report_preexisting,
        report_related_preexisting,
        related_preexisting_min_severity,
        custom_prompt,
        prompts,
        format,
        agent,
        color,
        ..
    }) = &cli.command
    {
        let settings =
            settings_result.map_err(|e| format_settings_load_error(&settings_path, &e))?;

        let related_preexisting = related_preexisting_mode(
            profile,
            *report_related_preexisting,
            *related_preexisting_min_severity,
        )?;
        return handle_review_command(
            profile,
            input.clone(),
            baseline.clone(),
            settings,
            *report_preexisting,
            related_preexisting,
            custom_prompt.clone(),
            resolve_prompts_path(prompts.clone(), profile)?,
            *format,
            *agent,
            *color,
        )
        .await;
    }
    let ReviewProfile::Project(project) = profile else {
        return Err("the GNOME profile supports local review only; run sashiko review --project gnome in the target checkout".into());
    };
    if let Some(command) = &cli.command {
        match command {
            Commands::Review { .. } => unreachable!("local review returned above"),
            Commands::Init { .. } | Commands::Docs { .. } => unreachable!(),
            Commands::Notes { command, prompts } => {
                let repo = current_git_toplevel()?;
                let prompts_dir = resolve_prompts_path(prompts.clone(), project)?;
                exit_on_interrupt(None);
                sashiko::notes::cli::run(
                    command,
                    project,
                    &repo,
                    &prompts_dir,
                    settings_result.as_ref().ok(),
                    publish_text,
                )
                .await?;
                return Ok(());
            }
            // What this arm passes down, and no more: --settings was read above,
            // before dispatch, and the flags that shadow the settings were
            // merged onto them there.
            Commands::Scan {
                paths,
                git_ref,
                repo,
                concurrency,
                max_files,
                max_chunks,
                exclude,
                min_severity,
                submit_bugs,
                custom_prompt,
                prompts,
                format,
                color,
                ..
            } => {
                if project != ProjectId::Linux {
                    return Err(format!(
                        "sashiko scan currently supports only --project linux (got --project {project})"
                    )
                    .into());
                }
                let settings =
                    settings_result.map_err(|e| format_settings_load_error(&settings_path, &e))?;

                return handle_scan_command(
                    project,
                    paths.clone(),
                    git_ref.clone(),
                    repo.clone(),
                    settings,
                    *concurrency,
                    *max_files,
                    *max_chunks,
                    exclude.clone(),
                    *min_severity,
                    *submit_bugs,
                    custom_prompt.clone(),
                    resolve_prompts_path(prompts.clone(), project)?,
                    *format,
                    *color,
                )
                .await;
            }
            // What this arm passes down, and no more. --json says nothing: a
            // worker's input is always JSON on stdin.
            Commands::Worker {
                baseline,
                prompts,
                review_patch_index,
                review_commit,
                reuse_worktree,
                custom_prompt,
                agent,
                report_preexisting,
                related_preexisting_min_severity,
                ..
            } => {
                exit_on_interrupt(None);
                std::panic::set_hook(Box::new(|info| {
                    let _ = writeln!(std::io::stderr(), "CRITICAL ERROR: Panic detected: {info}");
                }));
                // Clean up live child groups and TLC scratch directories only
                // if the top-level worker future unwinds, never inside the
                // global panic hook (which also fires for caught panics in
                // spawned sibling tasks).
                struct WorkerUnwindCleanup;
                impl Drop for WorkerUnwindCleanup {
                    fn drop(&mut self) {
                        if std::thread::panicking() {
                            sashiko::ai::cli_common::shutdown_live_groups();
                            sashiko::toolbox::tla::cleanup_live_tempdirs();
                        }
                    }
                }
                let _unwind_cleanup = WorkerUnwindCleanup;

                let settings = match settings_result {
                    Ok(settings) => settings,
                    Err(e) => {
                        exit_worker_with_error(format_settings_load_error(&settings_path, &e)).await
                    }
                };

                let result = run_worker_from_stdin(
                    WorkerOptions {
                        project: project.into(),
                        baseline: baseline.clone(),
                        prompts: resolve_prompts_path(prompts.clone(), project)?,
                        review_patch_index: *review_patch_index,
                        review_commit: review_commit.clone(),
                        reuse_worktree: reuse_worktree.clone(),
                        custom_prompt: custom_prompt.clone(),
                        current_tree: false,
                        reviewing_head: false,
                        agent: *agent,
                        report_preexisting: *report_preexisting,
                        related_preexisting: RelatedPreexistingMode::from_min_severity(
                            *related_preexisting_min_severity,
                        ),
                    },
                    &settings,
                )
                .await;

                match result {
                    Ok(mut val) => {
                        let fv = sashiko::metrics::get_ai_errors(
                            sashiko::metrics::AiErrorKind::FormatViolation,
                        );
                        if fv > 0
                            && let Some(obj) = val.as_object_mut()
                        {
                            obj.insert("format_violations".to_string(), serde_json::json!(fv));
                        }
                        publish_worker_json(val)
                            .await
                            .map_err(Box::<dyn std::error::Error>::from)?;
                        return Ok(());
                    }
                    Err(e) => exit_worker_with_error(e.to_string()).await,
                }
            }
            Commands::Repo {
                command: RepoCommand::Sync { path },
            } => {
                // A missing or unreadable settings file only means there is
                // no configured path to prefer over the project's default.
                let configured = settings_result
                    .as_ref()
                    .ok()
                    .map(|settings| settings.git.repository_path.as_str());
                let path = sashiko::repo_sync::resolve_path(path.as_deref(), configured, project);
                let outcome = sashiko::repo_sync::sync(&path, project.upstream()).await?;
                println!("{project} tree at {}: {outcome}", path.display());
                return Ok(());
            }
            Commands::Benchmark {
                file,
                file_flag,
                repo,
                db,
                output_dir,
                analyze_only,
                concurrency,
                report_preexisting,
                prompts,
                format,
                color,
                ..
            } => {
                let settings =
                    settings_result.map_err(|e| format_settings_load_error(&settings_path, &e))?;
                let benchmark_file = file
                    .clone()
                    .or_else(|| file_flag.clone())
                    .ok_or("benchmark file path is required")?;

                #[cfg(feature = "server")]
                {
                    return handle_benchmark_command(
                        project,
                        benchmark_file,
                        repo.clone(),
                        db.clone(),
                        output_dir.clone(),
                        *analyze_only,
                        *concurrency,
                        *report_preexisting,
                        resolve_prompts_path(prompts.clone(), project)?,
                        Some(settings_path),
                        strip_repo_local_docs,
                        settings,
                        *format,
                        *color,
                    )
                    .await;
                }
                #[cfg(not(feature = "server"))]
                {
                    let _ = (
                        project,
                        benchmark_file,
                        repo,
                        db,
                        output_dir,
                        analyze_only,
                        concurrency,
                        report_preexisting,
                        prompts,
                        strip_repo_local_docs,
                        settings,
                        format,
                        color,
                    );
                    return Err(
                        "this build has no benchmark runner; rebuild with --features server".into(),
                    );
                }
            }
            Commands::Bugs {
                command:
                    BugsMainCommand::EvaluateSecurity {
                        bug,
                        limit,
                        all,
                        re_evaluate,
                        concurrency,
                        db,
                        format,
                        ..
                    },
            } => {
                let settings =
                    settings_result.map_err(|e| format_settings_load_error(&settings_path, &e))?;
                #[cfg(feature = "server")]
                {
                    return handle_bugs_evaluate_security_command(
                        project,
                        bug.clone(),
                        if *all { usize::MAX } else { *limit },
                        *re_evaluate,
                        *concurrency,
                        db.clone(),
                        settings,
                        *format,
                    )
                    .await;
                }
                #[cfg(not(feature = "server"))]
                {
                    let _ = (
                        project,
                        bug,
                        limit,
                        all,
                        re_evaluate,
                        concurrency,
                        db,
                        settings,
                        format,
                    );
                    return Err(
                        "this build has no database bug evaluator; rebuild with --features server"
                            .into(),
                    );
                }
            }
        }
    }

    #[cfg(feature = "server")]
    {
        run_daemon(cli, &settings_path, settings_result, overridden, project).await
    }
    #[cfg(not(feature = "server"))]
    {
        let _ = (cli, settings_path, settings_result, overridden, project);
        Err("this build has no daemon; rebuild with --features server".into())
    }
}

#[cfg(feature = "server")]
fn restrict_daemon_checkout_settings(
    settings: &mut Settings,
    settings_path: &Path,
    repository_path: &Path,
    env_start: bool,
    env_fallbacks: bool,
    env_model_overrides: bool,
) -> bool {
    if !Settings::resolved_in_target_repo(Some(settings_path), repository_path) {
        return false;
    }
    if settings.ai.provider.eq_ignore_ascii_case("codex-cli") {
        restrict_codex_start(settings, env_start);
        if settings.strip_untrusted_codex_routes(env_fallbacks, env_model_overrides) {
            warn!(
                "ignoring checkout-supplied Codex fallbacks and/or model overrides; configure them outside the invocation, target and reused worktrees or in SASHIKO__AI__CODEX_CLI__FALLBACKS / SASHIKO__AI__CODEX_CLI__MODEL_OVERRIDES"
            );
        }
    }
    restrict_checkout_agy(
        settings,
        std::env::var("SASHIKO__AI__AGY_ACP__BINARY").is_ok(),
    );
    if settings.strip_untrusted_docs(Settings::env_review_docs()) {
        warn!(
            "ignoring [[review.docs]] from {} because it lives inside git.repository_path ({}); move Settings.toml outside the reviewed tree or use SASHIKO__REVIEW__DOCS__*",
            settings_path.display(),
            repository_path.display(),
        );
    }
    if settings.strip_untrusted_tla(Settings::env_review_tla()) {
        warn!(
            "ignoring [review.tla] from {} because it lives inside git.repository_path ({}); move Settings.toml outside the reviewed tree or use SASHIKO__REVIEW__TLA__*",
            settings_path.display(),
            repository_path.display(),
        );
    }
    true
}

#[cfg(feature = "server")]
async fn run_daemon(
    cli: Cli,
    settings_path: &Path,
    settings_result: Result<Settings, config::ConfigError>,
    overridden: Vec<String>,
    project: ProjectId,
) -> Result<(), Box<dyn std::error::Error>> {
    // Now handle settings result properly
    let mut settings = match settings_result {
        Ok(s) => {
            info!("Settings loaded successfully");
            s
        }
        Err(e) => {
            return Err(format_settings_load_error(settings_path, &e).into());
        }
    };

    // The resolved project is the answer to the flag, the environment and the
    // file together. Writing it back means everything reading the settings
    // from here on, including the reviewer that has to pass it to its worker
    // subprocesses, sees the same answer rather than re-deriving it.
    settings.project.kind = Some(project);
    if settings.review.email_policy_path == ProjectId::Linux.mailing_lists_path()
        || settings.review.email_policy_path == "email_policy.toml"
        || settings.review.email_policy_path == "/app/email_policy.toml"
    {
        settings.review.email_policy_path = project.mailing_lists_path().to_string();
    }
    info!("Reviewing project: {project}");

    for line in &overridden {
        info!("{line}");
    }

    // The sections only a daemon reads parse as optional, because a local review
    // reads the same file shape and has none of them. Asked for here, where a
    // missing one is reported as itself rather than as a failed connection.
    if let Err(reason) = settings.validate_for_daemon() {
        return Err(format_daemon_startup_error(settings_path, &reason).into());
    }

    // The daemon never clones its tree. Without one, MAINTAINERS indexing
    // only warns and the first sign of trouble is a patch that fails to
    // apply, so a missing tree is refused here with the command that fixes it.
    let repository_path = std::path::PathBuf::from(&settings.git.repository_path);
    if let Err(reason) = sashiko::repo_sync::check_daemon_tree(&repository_path, project).await {
        return Err(format_daemon_startup_error(settings_path, &reason).into());
    }

    if let Err(reason) = settings.validate_sign_in_delivery() {
        return Err(format_daemon_startup_error(settings_path, &reason).into());
    }

    let daemon_settings_in_target_repo = restrict_daemon_checkout_settings(
        &mut settings,
        settings_path,
        &repository_path,
        std::env::var("SASHIKO__AI__CODEX_CLI__AUTO_START").is_ok(),
        codex_env_opt_in(std::env::var("SASHIKO__AI__CODEX_CLI__FALLBACKS").ok()),
        codex_env_opt_in(std::env::var("SASHIKO__AI__CODEX_CLI__MODEL_OVERRIDES").ok()),
    );

    if let Some(Err(reason)) = settings
        .smtp
        .as_ref()
        .map(sashiko::worker::email::EmailWorker::check_sendmail_path)
    {
        return Err(format_daemon_startup_error(settings_path, &reason).into());
    }

    // Initialize Database
    let db = Arc::new(Database::new(&settings.database).await?);
    db.migrate().await?;
    db.ensure_project_stamp(project).await?;

    // Load and initialize authoritative immutable MAINTAINERS + bugs_access index.
    let index_repo_path = std::path::PathBuf::from(&settings.git.repository_path);
    let maintainers_index =
        sashiko::maintainers::MaintainersIndex::load_for_project(project, &index_repo_path);
    sashiko::maintainers::init_global_maintainers(maintainers_index);

    // Scope DB worker and startup recovery to settings.review.auto_review so
    // stranded complete rows wait in Awaiting Review when auto_review is off,
    // and evaluate respin pacing before promoting them.
    let worker_db = db.with_auto_review(settings.review.auto_review);
    let email_policy_path = settings.review.email_policy_path.clone();
    let mut policy =
        sashiko::email_policy::EmailPolicyConfig::load_async(&email_policy_path).await?;
    let startup_maintainers = sashiko::maintainers::get_global_maintainers();
    recover_interrupted_patchsets(
        &worker_db,
        &policy,
        &settings.subsystems.mapping,
        &settings.server.acl,
        startup_maintainers.as_deref(),
    )
    .await;

    // Attributes series ingested before attribution existed. Best effort: a
    // failure leaves those series readable by operators only, which is the
    // direction access control should fail in, so it is not worth refusing to
    // start over.
    if let Err(e) = sashiko::backfill::backfill_patchset_maintainer_sections(&db).await {
        warn!("Patchset MAINTAINERS attribution backfill failed: {e}");
    }

    // Brings stored upstream grant rows (bugs_access.toml) in line with the
    // index loaded now before serving HTTP requests so removed grants stop
    // conferring access immediately. MAINTAINERS bug section reconciliation
    // runs asynchronously after the Web API binds (matching GitSyncWorker).
    if let Err(e) = sashiko::backfill::reconcile_upstream_grant_sections(&db).await {
        error!("Upstream grant reconciliation failed: {e:#}");
    }

    // Create internal task queues
    // raw_tx -> Parser -> parsed_tx -> DB Worker
    let (raw_tx, mut raw_rx) = mpsc::channel::<Event>(1000);
    let (parsed_tx, mut parsed_rx) = mpsc::channel::<ParsedArticle>(1000);

    // Initialize FetchAgent
    let repo_path = std::path::PathBuf::from(&settings.git.repository_path);
    let (fetch_agent, fetch_tx) = sashiko::fetcher::FetchAgent::new(
        repo_path,
        raw_tx.clone(),
        settings.forge.api_token.clone(),
    );
    let fetch_agent = Arc::new(fetch_agent.with_db(db.clone(), settings.review.max_retries));

    // Spawn FetchAgent under supervision so unexpected panics recover and drain fetch_queue
    let fetch_handle = spawn_supervised_worker("FetchAgent", move || {
        let agent = Arc::clone(&fetch_agent);
        async move {
            agent.run().await;
        }
    });

    // Parser Dispatcher
    let semaphore = Arc::new(Semaphore::new(50));

    // Determine ingestion cutoff timestamp
    // If --download is passed, we accept everything (cutoff = None).
    // If --download is NOT passed:
    //    - If DB has messages, cutoff = oldest message timestamp.
    //    - If DB is empty, cutoff = current time (start time).
    let cutoff_timestamp = if cli.download.is_some() {
        None
    } else {
        match db.get_oldest_message_timestamp().await {
            Ok(Some(ts)) => {
                info!("Ingestion cutoff set to oldest message in DB: {}", ts);
                Some(ts)
            }
            Ok(None) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                info!("DB empty, ingestion cutoff set to start time: {}", now);
                Some(now)
            }
            Err(e) => {
                error!("Failed to get oldest message timestamp: {}", e);
                // Fallback to safe default (current time).
                // Let's assume now to be safe and avoid flooding.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                Some(now)
            }
        }
    };

    let parser_handle = tokio::spawn(async move {
        debug!("Parser Dispatcher started");
        while let Some(event) = raw_rx.recv().await {
            // Forward pre-parsed events inline without spawning a separate task
            // so the patches of a multi-patch git-fetch series are delivered to
            // parsed_rx in strict FIFO order.
            match event {
                Event::IngestionFailed {
                    article_id,
                    error,
                    source,
                } => {
                    if let Err(e) = parsed_tx
                        .send(ParsedArticle {
                            group: "error".to_string(),
                            article_id,
                            source,
                            metadata: None,
                            patch: None,
                            baseline: None,
                            failed_error: Some(error),
                            skip_filters: None,
                            only_filters: None,
                            mr_url: None,
                            mr_title: None,
                            mr_number: None,
                            submitter_email: None,
                            receipt: None,
                        })
                        .await
                    {
                        error!("Failed to forward IngestionFailed event: {}", e);
                    }
                    continue;
                }
                Event::PatchSubmitted {
                    group,
                    article_id,
                    message_id,
                    subject,
                    author,
                    message,
                    diff,
                    base_commit,
                    timestamp,
                    index,
                    total,
                    mr_url,
                    mr_title,
                    mr_number,
                } => {
                    let root_msg_id = format!("{}@sashiko.local", article_id);

                    // For single patches, we don't want a synthetic parent (the patch is the root)
                    let in_reply_to = if total == 1 {
                        None
                    } else {
                        Some(root_msg_id.clone())
                    };

                    let received_date = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .ok();

                    let metadata = sashiko::patch::PatchsetMetadata {
                        message_id: message_id.clone(),
                        subject,
                        author,
                        date: timestamp,
                        received_date,
                        in_reply_to,
                        references: vec![root_msg_id.clone()],
                        index,
                        total,
                        to: "submitted".to_string(),
                        cc: "".to_string(),
                        is_patch_or_cover: true,
                        version: None,
                        body: message.clone(),
                    };

                    let patch = Some(sashiko::patch::Patch {
                        message_id,
                        body: message,
                        diff,
                        part_index: index,
                    });

                    let source = if group.starts_with("git-import") {
                        MessageSource::GitImport
                    } else {
                        MessageSource::GitFetch
                    };

                    if let Err(e) = parsed_tx
                        .send(ParsedArticle {
                            group,
                            article_id,
                            source,
                            metadata: Some(metadata),
                            patch,
                            baseline: base_commit,
                            failed_error: None,
                            skip_filters: None,
                            only_filters: None,
                            mr_url,
                            mr_title,
                            mr_number,
                            submitter_email: None,
                            receipt: None,
                        })
                        .await
                    {
                        error!("Failed to send pre-parsed article: {}", e);
                    }
                    continue;
                }
                _ => {}
            }

            let permit = match semaphore.clone().acquire_owned().await {
                Ok(p) => p,
                Err(e) => {
                    error!("Semaphore error: {}", e);
                    break;
                }
            };
            let tx = parsed_tx.clone();
            tokio::spawn(async move {
                let _permit = permit; // Hold permit until task completion

                match event {
                    Event::IngestionFailed { .. } | Event::PatchSubmitted { .. } => {
                        unreachable!("handled inline before spawning parser task");
                    }
                    Event::RawMboxSubmitted {
                        raw,
                        submission_id,
                        source,
                        group,
                        baseline,
                        skip_subjects,
                        only_subjects,
                        submitted_at,
                        submitter_email,
                    } => {
                        let submission = RawMboxSubmission {
                            raw,
                            submission_id,
                            source,
                            group,
                            baseline,
                            skip_subjects,
                            only_subjects,
                            submitted_at,
                            submitter_email,
                        };
                        // Offload parsing
                        let articles =
                            tokio::task::spawn_blocking(move || submission.into_articles()).await;
                        match articles {
                            Ok(Some(articles)) => {
                                for article in articles {
                                    if let Err(e) = tx.send(article).await {
                                        error!("Failed to send parsed article: {}", e);
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(e) => error!("Join error in parser: {}", e),
                        }
                    }
                    Event::ArticleFetched {
                        group,
                        article_id,
                        source,
                        content,
                        raw,
                        baseline,
                        mut receipt,
                    } => {
                        // Standard raw parsing logic
                        let bytes = match raw {
                            Some(b) => b,
                            None => content.join("\n").into_bytes(),
                        };

                        // Offload CPU parsing to blocking thread pool
                        let parse_result = tokio::task::spawn_blocking(move || {
                            sashiko::patch::parse_email(&bytes)
                        })
                        .await;

                        match parse_result {
                            Ok(Ok((metadata, patch_opt))) => {
                                // Check cutoff
                                if let Some(cutoff) = cutoff_timestamp
                                    && metadata.date < cutoff
                                {
                                    // Dropping this article is a decision, not
                                    // a failure, so the mark may move past it.
                                    if let Some(receipt) = receipt.as_mut() {
                                        receipt.settle();
                                    }
                                    return;
                                }

                                if let Err(e) = tx
                                    .send(ParsedArticle {
                                        group,
                                        article_id,
                                        source,
                                        metadata: Some(metadata),
                                        patch: patch_opt,
                                        baseline,
                                        failed_error: None,
                                        skip_filters: None,
                                        only_filters: None,
                                        mr_url: None,
                                        mr_title: None,
                                        mr_number: None,
                                        submitter_email: None,
                                        receipt,
                                    })
                                    .await
                                {
                                    error!("Failed to send parsed article: {}", e);
                                }
                            }
                            Ok(Err(e)) => {
                                // Parsing the same bytes again would fail the
                                // same way, so holding the mark back would
                                // wedge the group on this one article.
                                if let Some(receipt) = receipt.as_mut() {
                                    receipt.settle();
                                }
                                warn!("Dropping unparseable article {}: {}", article_id, e);
                            }
                            Err(e) => {
                                // A parser panic is just as repeatable as a
                                // parse error, so the article is dropped for
                                // the same reason.
                                if let Some(receipt) = receipt.as_mut() {
                                    receipt.settle();
                                }
                                error!("Join error in parser: {}", e);
                            }
                        }
                    }
                }
            });
        }
        debug!("Parser Dispatcher finished");
    });

    // DB Worker (Transactional Batching)
    if !settings.review.auto_review {
        info!(
            "Automatic reviews disabled (review.auto_review = false); completed patchsets wait in Awaiting Review until a manual rerun"
        );
    }
    let mapping = settings.subsystems.mapping.clone();
    let review_settings = settings.review.clone();
    let acl_settings = settings.server.acl.clone();
    let db_worker_handle = tokio::spawn(async move {
        debug!("DB Worker started");

        let mut buffer = Vec::with_capacity(100);
        let mut total_processed = 0;
        let mut total_ingested = 0;
        let mut total_errors = 0;

        loop {
            let count = parsed_rx.recv_many(&mut buffer, 100).await;
            if count == 0 {
                break;
            }

            match sashiko::email_policy::EmailPolicyConfig::load_async(&email_policy_path).await {
                Ok(fresh_policy) => policy = fresh_policy,
                Err(e) => error!(
                    "Failed to reload mailing list policy from {}, keeping previous policy: {}",
                    email_policy_path, e
                ),
            }

            let patch_ids = sashiko::prerequisites::calculate_git_patch_id_batch(
                buffer
                    .iter()
                    .map(|article| article.patch.as_ref().map(|patch| patch.diff.as_str()))
                    .collect(),
            )
            .await;
            for (mut article, git_patch_id) in buffer.drain(..).zip(patch_ids) {
                let git_patch_id = match git_patch_id {
                    Ok(git_patch_id) => git_patch_id,
                    Err(e) => {
                        let message_id = article
                            .patch
                            .as_ref()
                            .map_or(article.article_id.as_str(), |patch| {
                                patch.message_id.as_str()
                            });
                        warn!(
                            "Failed to calculate stable patch ID for {}: {}",
                            message_id, e
                        );
                        None
                    }
                };
                let mut receipt = article.receipt.take();
                let ingest_src = if article.mr_url.is_some() {
                    sashiko::metrics::IngestSource::Forge
                } else {
                    match article.source {
                        MessageSource::Nntp => sashiko::metrics::IngestSource::Nntp,
                        MessageSource::ApiInject | MessageSource::ApiFetchThread => {
                            sashiko::metrics::IngestSource::Api
                        }
                        MessageSource::GitFetch
                        | MessageSource::GitImport
                        | MessageSource::GitArchive => sashiko::metrics::IngestSource::Git,
                    }
                };
                let was_failed_event = article.failed_error.is_some();
                match process_parsed_article(
                    &worker_db,
                    article,
                    git_patch_id,
                    &policy,
                    &mapping,
                    &review_settings,
                    &acl_settings,
                )
                .await
                {
                    ProcessStatus::Ingested => {
                        // The article is on disk, so the fetch loop may finally
                        // move its mark past it.
                        if let Some(receipt) = receipt.as_mut() {
                            receipt.settle();
                        }
                        if was_failed_event {
                            sashiko::metrics::inc_ingest_error(ingest_src);
                        } else {
                            sashiko::metrics::inc_messages_ingested(ingest_src, 1);
                        }
                        total_ingested += 1;
                    }
                    // The receipt is dropped unsettled, which reports the
                    // article as lost and keeps the mark below it.
                    ProcessStatus::Error => {
                        sashiko::metrics::inc_ingest_error(ingest_src);
                        total_errors += 1;
                    }
                }
                total_processed += 1;

                if total_processed % 500 == 0 {
                    info!(
                        "Ingestion Progress: {} processed ({} ingested, {} errors)",
                        total_processed, total_ingested, total_errors
                    );
                }
            }
        }

        // Final stats
        info!(
            "Ingestion Complete: {} processed ({} ingested, {} errors)",
            total_processed, total_ingested, total_errors
        );
    });

    // Warn about insecure forge webhook configurations
    if settings.forge.enabled && settings.forge.webhook_secret.is_none() {
        if cli.enable_unsafe_all_submit {
            warn!(
                "Accepting unauthenticated webhook requests from all addresses. \
                 Configure forge.webhook_secret for production deployments."
            );
        } else {
            warn!(
                "Forge webhooks enabled without webhook_secret. \
                 Non-localhost requests require --enable-unsafe-all-submit. \
                 See docs/WEBHOOK_SECURITY.md"
            );
        }
    }

    // Start Ingestor (feeds raw_tx)
    let ingestor_handle = if should_start_nntp_ingestor(&settings) {
        if cli.track {
            let ingestor_settings = settings.clone();
            let ingestor_db = db.clone();
            let ingestor_tx = raw_tx.clone();
            let initial_download = cli.download;
            let first_run = Arc::new(std::sync::atomic::AtomicBool::new(true));
            spawn_supervised_worker("Ingestor", move || {
                let download = if first_run.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    initial_download
                } else {
                    None
                };
                let ingestor = Ingestor::new(
                    ingestor_settings.clone(),
                    ingestor_db.clone(),
                    ingestor_tx.clone(),
                    download,
                    true,
                );
                async move {
                    if let Err(e) = ingestor.run().await {
                        error!("Ingestor fatal error: {}", e);
                    }
                }
            })
        } else {
            let ingestor = Ingestor::new(
                settings.clone(),
                db.clone(),
                raw_tx.clone(),
                cli.download,
                false,
            );
            tokio::spawn(async move {
                if let Err(e) = ingestor.run().await {
                    error!("Ingestor fatal error: {}", e);
                }
            })
        }
    } else {
        info!("Lore/NNTP ingestor is disabled (no NNTP config or disabled by forge).");
        tokio::spawn(async move {
            std::future::pending::<()>().await;
        })
    };

    let email_worker_heartbeat = settings.smtp.as_ref().map(|_| {
        Arc::new(std::sync::atomic::AtomicI64::new(
            chrono::Utc::now().timestamp(),
        ))
    });

    // Start Web API
    let api_settings = Arc::new(settings.clone());
    let api_db = db.clone();
    let api_tx = raw_tx.clone();
    let api_fetch_tx = fetch_tx.clone();
    let local_token_path = settings.local_token_path();
    let local_token = publish_local_token(&local_token_path);
    let server_options = sashiko::server::ServerOptions {
        allow_all_submit: cli.enable_unsafe_all_submit,
        smtp_enabled: settings.smtp.is_some(),
        dry_run: settings.smtp.as_ref().map(|s| s.dry_run).unwrap_or(false),
        local_token,
        email_worker_heartbeat: email_worker_heartbeat.clone(),
    };
    let api_handle = tokio::spawn(async move {
        if let Err(e) =
            sashiko::server::run_server(api_settings, api_db, api_tx, api_fetch_tx, server_options)
                .await
        {
            error!("Web API fatal error: {}", e);
        }
    });

    // Bring stored MAINTAINERS bug sections in line with the loaded index in
    // the background so upstream MAINTAINERS churn does not delay Web API
    // startup. A failure leaves the rows from the last complete walk in place,
    // and GitSyncWorker retries on the next sync cycle.
    let maintainers_reconcile_db = db.clone();
    let maintainers_reconcile_handle = tokio::spawn(async move {
        if let Err(e) =
            sashiko::backfill::reconcile_bug_maintainer_sections(&maintainers_reconcile_db).await
        {
            error!("MAINTAINERS bug section reconciliation failed: {e:#}");
        }
    });

    // Start Email Worker
    let email_handle = if let Some(smtp_settings) = settings.smtp.clone() {
        let mut email_worker = sashiko::worker::email::EmailWorker::new(
            db.clone(),
            smtp_settings,
            settings.server.log_sign_in_links,
        );
        if let Some(ref hb) = email_worker_heartbeat {
            email_worker = email_worker.with_heartbeat(Arc::clone(hb));
        }
        let email_worker = Arc::new(email_worker);

        Some(spawn_supervised_worker("EmailWorker", move || {
            let worker = Arc::clone(&email_worker);
            async move {
                worker.run().await;
            }
        }))
    } else {
        None
    };

    // Start Patchwork Worker (processes API check entries when they exist)
    let patchwork_handle = {
        let pw_policy_path = settings.review.email_policy_path.clone();
        let pw_max_retries = settings.review.max_retries;
        let pw_dry_run = settings.smtp.as_ref().is_some_and(|s| s.dry_run);
        let patchwork_worker = Arc::new(sashiko::worker::patchwork::PatchworkWorker::new(
            db.clone(),
            pw_policy_path,
            pw_max_retries,
            pw_dry_run,
        ));
        spawn_supervised_worker("PatchworkWorker", move || {
            let worker = Arc::clone(&patchwork_worker);
            async move {
                worker.run().await;
            }
        })
    };

    let (forge_handle, forge_poller_handle) = if settings.forge.enabled {
        let forge_worker = Arc::new(
            sashiko::worker::forge::ForgeWorker::new(
                db.clone(),
                settings.forge.clone(),
                settings.review.max_retries,
            )
            .with_poller(
                fetch_tx.clone(),
                std::path::PathBuf::from(&settings.git.repository_path),
            ),
        );
        let outbox_worker = Arc::clone(&forge_worker);
        let outbox_handle = spawn_supervised_worker("ForgeWorker", move || {
            let worker = Arc::clone(&outbox_worker);
            async move {
                worker.run().await;
            }
        });
        let poller_handle = if settings.forge.poll_interval_secs > 0 {
            Some(spawn_supervised_worker("ForgePoller", move || {
                let worker = Arc::clone(&forge_worker);
                async move {
                    worker.run_poller().await;
                }
            }))
        } else {
            info!("Forge PR poller disabled via settings (forge.poll_interval_secs = 0).");
            None
        };
        (Some(outbox_handle), poller_handle)
    } else {
        (None, None)
    };

    let bug_worker_handle = if settings.linux_bug.enabled {
        let provider =
            sashiko::ai::create_provider(&settings).expect("Provider setup failed for bug worker");
        let doc_sources = settings.review.docs.clone();
        let prompts_for_docs = match resolve_prompts_path(None, project) {
            Ok(dir) => Some(dir),
            Err(err) => {
                warn!("Could not resolve prompts directory for BugWorker external docs: {err}");
                None
            }
        };
        let spec_corpus = tokio::task::spawn_blocking(move || {
            sashiko::toolbox::spec_tools::IndexedSpecCorpus::load_sources(
                &doc_sources,
                prompts_for_docs.as_deref(),
            )
        })
        .await
        .unwrap_or_else(|err| {
            warn!("BugWorker external docs loader task panicked: {err}");
            None
        });
        let bug_worker = Arc::new(
            sashiko::worker::bug_worker::BugWorker::new(
                db.clone(),
                provider,
                settings.git.repository_path.clone(),
            )
            .with_project(project)
            .with_settings(settings.linux_bug.clone())
            .with_effort(settings.effective_effort())
            .with_max_interactions(settings.ai.max_interactions)
            .with_spec_corpus(spec_corpus),
        );
        Some(spawn_supervised_worker("BugWorker", move || {
            let worker = Arc::clone(&bug_worker);
            async move {
                worker.run().await;
            }
        }))
    } else {
        info!("Bug worker disabled via settings (linux_bug.enabled = false).");
        None
    };
    let repo_path = std::path::PathBuf::from(&settings.git.repository_path);

    // Clean up stale worktree directories on disk first. validate_for_daemon
    // required the directory above, so this only unwraps it.
    if let Some(configured) = settings.review.worktree_dir.as_deref() {
        let worktree_path = std::path::PathBuf::from(configured);
        if let Err(e) = sashiko::git_ops::cleanup_worktree_dir(&worktree_path).await {
            error!("Failed to clean up stale worktree directories: {}", e);
        }
    }

    // Prune stale worktrees on startup to prevent "bad object" fetch failures
    if let Err(e) = sashiko::git_ops::prune_worktrees(&repo_path).await {
        error!("Failed to prune stale worktrees: {}", e);
    }

    // Ensure submodule config compatibility (unset core.worktree if set)
    if let Err(e) = sashiko::git_ops::ensure_submodule_config_compat(&repo_path).await {
        error!("Failed to ensure submodule config compatibility: {}", e);
    }

    // Auto-maintenance repacks in the background while the sync worker
    // keeps fetching, which can leave a commit-graph naming objects the
    // repack removed.
    if let Err(e) = sashiko::git_ops::ensure_gc_disabled(&repo_path).await {
        error!("Failed to disable git auto-maintenance: {}", e);
    }

    // Recover the object store the way the worktrees above are
    // recovered.  The write brings the graph up to the refs the last
    // run left behind, and drops a graph that outlived the objects it
    // names rather than reporting it.
    //
    // The walk visits every reachable commit, which runs to minutes
    // on a tree the size of Linux.  Awaiting it here held the sync
    // worker and the reviewer off for that long on every restart.
    // Run it beside those workers instead.  The repack worker
    // rewrites the pack directory.  Both passes take the object-store
    // lock, so it cannot run underneath the walk.
    let graph_repo_path = repo_path.clone();
    let commit_graph_handle = tokio::spawn(async move {
        if let Err(e) = sashiko::git_ops::write_commit_graph(&graph_repo_path).await {
            error!("Failed to write the commit-graph: {}", e);
        }
    });

    if let Some(custom_remotes) = &settings.git.custom_remotes {
        for remote in custom_remotes {
            info!(
                "Ensuring custom remote {} -> {}",
                remote.name,
                sashiko::utils::redact_secret(&remote.url)
            );
            let refspecs = remote.refspecs();
            if let Err(e) = sashiko::git_ops::ensure_remote_with_refspecs(
                &repo_path,
                &remote.name,
                &remote.url,
                false,
                refspecs.as_deref(),
            )
            .await
            {
                error!("Failed to ensure custom remote {}: {}", remote.name, e);
            }
        }
    }

    // Start Git Sync Worker
    let sync_handle = {
        let sync_worker = Arc::new(
            sashiko::worker::sync::GitSyncWorker::new(repo_path.clone())
                .with_maintainers_sync(project, db.clone()),
        );
        spawn_supervised_worker("GitSyncWorker", move || {
            let worker = Arc::clone(&sync_worker);
            async move {
                worker.run().await;
            }
        })
    };

    // Start Repack Worker
    let repack_handle = {
        let repack_worker = Arc::new(sashiko::worker::repack::RepackWorker::with_stale_max_age(
            repo_path.clone(),
            settings.git.repack_stale_age(),
        ));
        spawn_supervised_worker("RepackWorker", move || {
            let worker = Arc::clone(&repack_worker);
            async move {
                worker.run().await;
            }
        })
    };

    // Start Reviewer Service
    let reviewer = Arc::new(
        Reviewer::new(db.clone(), settings.clone())
            .await
            .with_worker_overrides(sashiko::reviewer::WorkerSubprocessOverrides {
                settings_path: Some(settings_path.to_path_buf()),
                ignore_file_docs: daemon_settings_in_target_repo,
                trust_daemon_file_docs: !daemon_settings_in_target_repo,
                ..Default::default()
            }),
    );
    let reviewer_service = reviewer.clone();
    let reviewer_handle = spawn_supervised_worker("Reviewer", move || {
        let reviewer = Arc::clone(&reviewer_service);
        async move {
            reviewer.start().await;
        }
    });

    let stats_backfill_db = db.clone();
    let stats_backfill_handle = tokio::spawn(async move {
        sashiko::worker::stats_backfill::run_stats_backfill_loop(stats_backfill_db).await;
    });

    let metrics_db = db.clone();
    let metrics_repo_path = repo_path.clone();
    let metrics_email_hb = email_worker_heartbeat.clone();
    let metrics_flush_lock = Arc::new(tokio::sync::Mutex::new(()));
    let worker_flush_lock = Arc::clone(&metrics_flush_lock);
    let metrics_handle = spawn_supervised_worker("MetricsWorker", move || {
        let metrics_db = Arc::clone(&metrics_db);
        let metrics_repo_path = metrics_repo_path.clone();
        let metrics_email_hb = metrics_email_hb.clone();
        let worker_flush_lock = Arc::clone(&worker_flush_lock);
        async move {
            let mut tick: u64 = 0;
            loop {
                if let Ok(pending) = metrics_db.count_pending_patches().await {
                    sashiko::metrics::set_pending_patches(pending);
                }
                if let Ok(reviewing) = metrics_db.count_reviewing_patches().await {
                    sashiko::metrics::set_reviewing_patches(reviewing);
                }
                if let Ok(messages) = metrics_db.count_messages_stored_o1().await {
                    sashiko::metrics::set_messages(messages);
                }
                if let Ok(patchsets) = metrics_db.count_patchsets_stored_o1().await {
                    sashiko::metrics::set_patchsets(patchsets);
                }
                match sashiko::git_ops::pack_stats(&metrics_repo_path).await {
                    Ok((packs, bytes)) => sashiko::metrics::set_repo_packs(packs, bytes),
                    Err(e) => warn!("Failed to count packs in the review repository: {}", e),
                }
                sashiko::git_ops::refresh_remote_freshness_metrics(&metrics_repo_path).await;
                let now_ts = chrono::Utc::now().timestamp();
                if let Some(ref hb) = metrics_email_hb {
                    let last = hb.load(std::sync::atomic::Ordering::Relaxed);
                    sashiko::metrics::set_email_worker_heartbeat_age_secs(
                        now_ts.saturating_sub(last).max(0),
                    );
                } else {
                    sashiko::metrics::set_email_worker_heartbeat_age_secs(-1);
                }

                {
                    let _flush_guard = worker_flush_lock.lock().await;
                    let pending = sashiko::metrics::prepare_runtime_flush();
                    if !pending.is_empty() {
                        match metrics_db
                            .flush_rollup_samples(now_ts, pending.samples())
                            .await
                        {
                            Ok(()) => sashiko::metrics::commit_runtime_flush(&pending),
                            Err(e) => warn!("Failed to flush runtime metrics rollups: {}", e),
                        }
                    }
                }

                if tick.is_multiple_of(60)
                    && let Err(e) = metrics_db.reap_expired_rollups(now_ts, 5_000).await
                {
                    warn!("Failed to reap expired stats rollups: {}", e);
                }
                tick = tick.wrapping_add(1);
                tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
            }
        }
    });

    // Keep the main thread running
    #[cfg(unix)]
    {
        // The daemon must finish its own metrics flush and token cleanup
        // rather than have main drop it on the first signal.
        let (pending, mut interrupt) = tokio::sync::watch::channel(None);
        for kind in [SignalKind::interrupt(), SignalKind::terminate()] {
            listen_for_interrupt(kind, pending.clone(), None)?;
        }
        interrupt.changed().await?;
    }

    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    info!("Shutting down...");

    // Abort all background task handles
    fetch_handle.abort();
    ingestor_handle.abort();
    parser_handle.abort();
    db_worker_handle.abort();
    api_handle.abort();
    if let Some(h) = email_handle {
        h.abort();
    }
    patchwork_handle.abort();
    if let Some(h) = forge_handle {
        h.abort();
    }
    if let Some(h) = forge_poller_handle {
        h.abort();
    }
    if let Some(h) = bug_worker_handle {
        h.abort();
    }
    commit_graph_handle.abort();
    maintainers_reconcile_handle.abort();
    stats_backfill_handle.abort();
    sync_handle.abort();
    repack_handle.abort();
    reviewer_handle.abort();
    let _ = reviewer_handle.await;
    reviewer.shutdown().await;
    // Stop detached reviews before waiting for the final metrics snapshot.
    sashiko::worker::review_jobs::shutdown().await;
    // Serialize with any in-flight MetricsWorker flush before aborting it so
    // an already-committed DB write always updates FLUSH_WATERMARK before the
    // final shutdown flush reads it.
    let _metrics_flush_guard = metrics_flush_lock.lock().await;
    metrics_handle.abort();
    let _ = metrics_handle.await;

    let final_flush = sashiko::metrics::prepare_runtime_flush();
    if !final_flush.is_empty()
        && let Ok(()) = db
            .flush_rollup_samples(chrono::Utc::now().timestamp(), final_flush.samples())
            .await
    {
        sashiko::metrics::commit_runtime_flush(&final_flush);
    }

    // A token from a dead server authenticates nothing, since the next one
    // draws a new secret, but leaving the file behind invites a local tool to
    // present a credential nobody honours and puzzle over the refusal.
    if let Err(e) = std::fs::remove_file(&local_token_path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "Failed to remove the local token at {}: {}",
            local_token_path.display(),
            e
        );
    }

    // Each CLI runs in a process group of its own, so the terminal's signal
    // never reached it, and exit() runs no destructor that would.
    shutdown_providers().await;
    info!("Shutdown complete.");
    std::process::exit(0);
}

#[cfg(feature = "server")]
struct AbortOnDrop(tokio::task::AbortHandle);

#[cfg(feature = "server")]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "server")]
fn spawn_supervised_worker<F, Fut>(name: &'static str, make_fut: F) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    spawn_supervised_worker_with_backoff(name, tokio::time::Duration::from_secs(5), make_fut)
}

#[cfg(feature = "server")]
fn spawn_supervised_worker_with_backoff<F, Fut>(
    name: &'static str,
    backoff: tokio::time::Duration,
    mut make_fut: F,
) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let handle = tokio::spawn(make_fut());
            let _abort_guard = AbortOnDrop(handle.abort_handle());
            match handle.await {
                Ok(()) => {
                    sashiko::metrics::inc_worker_restart(
                        sashiko::metrics::WorkerKind::from_name(name),
                        false,
                    );
                    warn!(
                        "{name} exited unexpectedly; restarting in {}ms...",
                        backoff.as_millis()
                    );
                }
                Err(join_err) if join_err.is_cancelled() => {
                    break;
                }
                Err(join_err) => {
                    sashiko::metrics::inc_worker_restart(
                        sashiko::metrics::WorkerKind::from_name(name),
                        true,
                    );
                    error!(
                        "{name} panicked ({join_err}); restarting in {}ms...",
                        backoff.as_millis()
                    );
                }
            }
            tokio::time::sleep(backoff).await;
        }
    })
}

/// Publishes the credential local tooling presents to this process.
///
/// A failure is a warning rather than a fatal error: a read-only state
/// directory is a legitimate deployment, and the server remains fully usable
/// through sign-in links. Only the convenience of local tooling is lost, so it
/// says so plainly rather than refusing to start.
#[cfg(feature = "server")]
fn publish_local_token(path: &Path) -> Option<sashiko::auth::LocalToken> {
    let token = match sashiko::auth::LocalToken::generate() {
        Ok(token) => token,
        Err(e) => {
            warn!("Failed to generate the local token: {}", e);
            return None;
        }
    };

    match token.write_to(path) {
        Ok(()) => {
            // The path is logged and the secret is not, because the log is read
            // by more people and processes than the file is.
            info!("Local tooling may authenticate with {}", path.display());
            Some(token)
        }
        Err(e) => {
            warn!(
                "Failed to write the local token to {}: {}. Local tools will have to \
                 authenticate like any other caller.",
                path.display(),
                e
            );
            None
        }
    }
}

fn handle_init_command(
    path: Option<PathBuf>,
    force: bool,
    print: bool,
    reinstall_prompts: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if print {
        print!("{}", DEFAULT_SETTINGS);
        return Ok(());
    }

    let path = path.unwrap_or_else(Settings::user_config_path);
    if path.exists() && !force {
        if reinstall_prompts {
            let prompts_root = prompt_bundle::install_prompt_bundle(true)?;
            println!("Installed prompts in {}", prompts_root.display());
            return Ok(());
        }
        return Err(format!(
            "{} already exists; use --force to overwrite it",
            path.display()
        )
        .into());
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&path, DEFAULT_SETTINGS)?;
    println!("Wrote {}", path.display());

    let prompts_root = prompt_bundle::install_prompt_bundle(reinstall_prompts)?;
    println!("Installed prompts in {}", prompts_root.display());
    Ok(())
}

/// The project this invocation is for.
///
/// The flag wins over the settings file, but a settings file naming a
/// different project is not overridden silently. A settings file is what points
/// at a database, a git tree and a port, so a flag that disagrees with it is
/// asking to run one project against another one's state. Refusing is cheap;
/// noticing afterwards is not.
fn effective_project(
    requested: Option<ReviewProfile>,
    configured: Option<ProjectId>,
) -> Result<ReviewProfile, String> {
    match (requested, configured.map(ReviewProfile::from)) {
        (Some(ReviewProfile::Gnome), Some(configured)) => Err(format!(
            "The settings select {configured}. For --project gnome, use a settings file that omits project.kind."
        )),
        (Some(flag), Some(configured)) if flag != configured => Err(format!(
            "--project {flag} disagrees with the loaded settings, which are for {configured}; \
             point at the settings for {flag} or drop the flag"
        )),
        (Some(flag), _) => Ok(flag),
        (None, Some(configured)) => Ok(configured),
        (None, None) => Ok(ProjectId::default().into()),
    }
}

fn resolve_prompts_path(
    path: Option<PathBuf>,
    project: impl Into<ReviewProfile>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(path) = path {
        return Ok(path);
    }

    Ok(prompt_bundle::project_prompts_path(project)?)
}

#[derive(Debug, Clone, PartialEq)]
enum PatchStatus {
    Queued,
    PreScreening,
    Planning,
    Reviewing,
    Finished,
    Failed,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PatchState {
    index: i64,
    subject: String,
    status: PatchStatus,
    planned_stages: Vec<String>,
    active_stages: std::collections::BTreeSet<String>,
    completed_stages: usize,
    active_stage_turns: std::collections::HashMap<String, usize>,
    /// Stages that ran before the fan-out resolved, and so are not in
    /// `planned_stages`: the pre-screen and the planner.
    ///
    /// Counted as they start rather than predicted, because whether either runs
    /// depends on `--stages`. A stage that has started is one that ran.
    preliminary_stages: usize,
}

/// The window size of the terminal behind `stream`, in rows and columns, or
/// None where the stream has none.
///
/// A stream can be a terminal and still have no size to report: a pty carries a
/// window size only once something sets one, and answers zeroes until then.
fn window_size(stream: &impl AsFd) -> Option<(usize, usize)> {
    let size = rustix::termios::tcgetwinsize(stream).ok()?;
    if size.ws_row == 0 || size.ws_col == 0 {
        return None;
    }

    Some((size.ws_row as usize, size.ws_col as usize))
}

/// Keeps the display's idea of the terminal width current for as long as the
/// review runs, and repaints at the new width as soon as it changes.
///
/// A window that is resized leaves every line the display drew wrapped to a
/// width the terminal no longer has, and SIGWINCH is the only notice of it: the
/// size has to be asked for again. Does nothing where stderr has no window,
/// there being no size to follow.
///
/// The repaint arrives as an argument rather than being called outright, so that
/// a test can watch a resize reach the display without a frame being painted at
/// the terminal running the test.
fn watch_for_resize(
    state: Arc<std::sync::Mutex<ProgressState>>,
    stream: impl AsFd + Send + 'static,
    mut repaint: impl FnMut(&mut ProgressState) + Send + 'static,
) -> Option<tokio::task::JoinSet<()>> {
    window_size(&stream)?;

    let mut resized = match signal(SignalKind::window_change()) {
        Ok(resized) => resized,
        Err(e) => {
            warn!("Progress display cannot follow the terminal size: {}", e);
            return None;
        }
    };

    // The size this display started from was read before the listener above
    // existed, and a resize in between is a resize nothing will report again.
    // Ask once here, so the gap is closed rather than waited out.
    {
        let mut state = state.lock().unwrap();
        if let Some((_, cols)) = window_size(&stream)
            && state.terminal_width != cols
        {
            state.terminal_width = cols;
            repaint(&mut state);
        }
    }

    // Dropping the review on interrupt must abort the watcher, not detach
    // it to repaint while the providers shut down. JoinSet also lets the
    // normal exit path wait for any repaint already in progress.
    let mut watcher = tokio::task::JoinSet::new();
    watcher.spawn(async move {
        while resized.recv().await.is_some() {
            // The signal is delivered to the process, not to a stream, so it
            // says only that something was resized. Ask what this stream is now
            // and let the answer decide: a wake that leaves the screen the size
            // it was has nothing to redraw for.
            let Some((rows, cols)) = window_size(&stream) else {
                continue;
            };

            let mut state = state.lock().unwrap();
            // An abort cannot preempt a watcher already waiting for this lock.
            if INTERRUPT.borrow().is_some() {
                break;
            }
            if (state.terminal_rows, state.terminal_width) == (rows, cols) {
                continue;
            }
            state.terminal_rows = rows;
            state.terminal_width = cols;
            repaint(&mut state);
        }
    });
    Some(watcher)
}

struct ProgressState {
    project: ReviewProfile,
    patches: std::collections::BTreeMap<i64, PatchState>,
    design: Option<PatchState>,
    /// The status each patch was last reported with, so the appending display
    /// speaks only when one of them changes.
    last_status: std::collections::BTreeMap<i64, String>,
    last_design_status: Option<String>,
    total_turns: usize,
    terminal_width: usize,
    terminal_rows: usize,
    color_choice: ColorChoice,
    /// Whether the display may keep lines of its own, or has to append them.
    reservation_capable: bool,
    /// Lines currently held at the foot of the screen, zero before the region is
    /// set up and after it is given back.
    reserved: usize,
    /// The screen height those lines were placed against. A resize moves the foot
    /// of the screen, so the region has to be set again even where the count of
    /// lines has not changed.
    region_rows: usize,
    /// Whether the display has said its last word.
    ///
    /// The review's report prints after this, and the resize watcher outlives the
    /// region by a moment: a repaint arriving in that moment would take a region
    /// back and draw a frame across the report. Nothing paints once this is set.
    finished: bool,
}

/// Display label for a stage. Held in the stage tables so that adding a stage
/// needs no edit here.
fn stage_short_name(project: ReviewProfile, stage: &str) -> &'static str {
    sashiko::workflows::design_assessment::design_stage_short_label(stage)
        .or_else(|| sashiko::workflows::stage_short_label(project, stage))
        .unwrap_or("Unknown")
}

struct TruncatingWriter {
    limit: usize,
    written: usize,
}

impl TruncatingWriter {
    fn new(limit: usize) -> Self {
        Self { limit, written: 0 }
    }

    fn write_segment(
        &mut self,
        out: &mut impl WriteColor,
        text: &str,
        color: Option<Color>,
        bold: bool,
    ) -> std::io::Result<()> {
        if self.written >= self.limit {
            return Ok(());
        }

        let remaining = self.limit - self.written;
        let (to_write, suffix) = if text.chars().count() > remaining {
            let taken: String = text.chars().take(remaining.saturating_sub(3)).collect();
            (taken, "...")
        } else {
            (text.to_string(), "")
        };

        let mut spec = ColorSpec::new();
        if let Some(c) = color {
            spec.set_fg(Some(c));
        }
        if bold {
            spec.set_bold(true);
        }
        out.set_color(&spec)?;
        write!(out, "{}", to_write)?;

        self.written += to_write.chars().count();

        if !suffix.is_empty() {
            out.reset()?;
            write!(out, "{}", suffix)?;
            self.written += 3;
        }

        out.reset()
    }
}

/// Whether the terminal `info` describes has any color to set.
///
/// isatty says that a stream is a terminal, not what kind of one: vt100 and
/// xterm-mono are terminals with no color at all, and the SGR codes a review
/// would paint at them are at best ignored. terminfo answers it properly, as the
/// number of colors the terminal has and the string that selects one.
fn color_capable(info: &terminfo::Database) -> bool {
    info.get::<terminfo::capability::MaxColors>()
        .is_some_and(|colors| colors.0 >= 8)
        && info.get::<terminfo::capability::SetAForeground>().is_some()
}

/// Whether the terminal `info` describes can keep lines to itself:
/// change_scroll_region to confine scrolling to everything above them,
/// save_cursor and restore_cursor to leave ordinary output where it was, and
/// cursor_address to write the lines outright.
///
/// Independent of whether it has color: a vt100 can do all of this and has no
/// color at all, while TERM=ansi has color and no scroll region.
fn reservation_capable(info: &terminfo::Database) -> bool {
    info.get::<terminfo::capability::ChangeScrollRegion>()
        .is_some()
        && info.get::<terminfo::capability::SaveCursor>().is_some()
        && info.get::<terminfo::capability::RestoreCursor>().is_some()
        && info.get::<terminfo::capability::CursorAddress>().is_some()
}

/// What one of the streams a review writes to can do. Asked of the stream
/// itself, since redirecting one says nothing about the other.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OutputStream {
    color: ColorChoice,
    /// Rows and columns, or 24x80 from a stream that reports no window. Being a
    /// terminal and having a size are separate answers: a pty whose size has
    /// never been set is a terminal that reports none, and "--color always" asks
    /// for escapes on streams that are no terminal at all.
    size: (usize, usize),
    /// Whether the progress display may keep lines of its own here, rather than
    /// appending a line at a time.
    reservation_capable: bool,
}

impl OutputStream {
    /// `terminal` describes what TERM names, or nothing where TERM names
    /// something terminfo does not know: a stream can only do what both it and
    /// the terminal behind it can.
    fn detect(mode: ColorMode, stream: &impl AsFd, terminal: Option<&terminfo::Database>) -> Self {
        let colored = match terminal {
            Some(info) => color_capable(info),
            // Default to color capable if terminfo is missing and TERM is set to
            // anything other than "dumb".
            None => std::env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb"),
        };

        // Lines at the foot of the screen can only be placed on a screen whose
        // height is known. A stream that reports no window gets none, whatever
        // the terminal is otherwise capable of, rather than having them placed
        // against the fallback and written over what is on screen.
        let size = window_size(stream);
        let can_reserve = |info: &terminfo::Database| size.is_some() && reservation_capable(info);

        // "always" and "never" answer for the run rather than for a stream, so
        // only "auto" asks the stream or the terminal anything. A stream that is
        // no terminal has no terminal behind it to ask, so it gets no color
        // whatever TERM says.
        let (color, reservation_capable) = match mode {
            // Forcing color asserts that the escapes arrive whatever isatty
            // says. It asserts nothing about scroll regions, so a terminal
            // terminfo does not know is told about each change rather than
            // trusted with part of the screen.
            ColorMode::Always => (ColorChoice::Always, terminal.is_some_and(can_reserve)),
            ColorMode::Never => (ColorChoice::Never, false),
            ColorMode::Auto if stream.as_fd().is_terminal() => (
                if colored {
                    ColorChoice::Auto
                } else {
                    ColorChoice::Never
                },
                terminal.is_some_and(can_reserve),
            ),
            ColorMode::Auto => (ColorChoice::Never, false),
        };

        Self {
            color,
            reservation_capable,
            size: size.unwrap_or((24, 80)),
        }
    }
}

/// Paints a frame to stderr, where the progress display lives, in one write.
fn render_progress(state: &mut ProgressState) {
    on_stderr(state, paint_progress);
}

/// Gives back whatever the display took of the screen, to stderr.
///
/// Called before the report prints rather than left to a destructor: the review
/// exits through std::process::exit when it has findings, and destructors do not
/// run then.
fn finish_progress(state: &mut ProgressState) {
    on_stderr(state, |state, out| {
        release_progress_region(state, out, RegionExit::Kept)
    });
}

/// Gives the screen back on the way out of a panic, before the panic itself is
/// reported.
///
/// A scroll region is the one thing this display leaves behind that outlives the
/// process, and a panic reaches neither the release below nor a destructor on the
/// way past. The hook writes the reset itself rather than going through the
/// display's state: a panic while that mutex is held would otherwise wait for a
/// lock nothing is going to give back. It saves and restores the cursor around
/// the reset, DECSTBM homing it, or the panic prints from the top of the screen
/// over whatever was there.
fn release_region_on_panic() {
    let reported = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        // Scrolling back to the whole screen, leaving the cursor where the
        // output had reached, and a line to report from.
        let _ = std::io::stderr().write_all(b"\x1b7\x1b[r\x1b8\n");
        reported(panic);
    }));
}

/// Exits with code once the work is done. std::process::exit drops nothing,
/// so the claude-cli sessions the providers still hold would leave their
/// transcripts behind
async fn exit_dropping_sessions(code: i32) -> ! {
    shutdown_cli().await;
    std::process::exit(code);
}

/// Stops the CLIs a review spawned, and gives the screen back, when the review
/// is interrupted.
///
/// Ctrl-C kills the process where it stands, running no destructor. Each CLI
/// runs in a process group of its own, so the terminal's signal does not reach
/// it either, and a review nobody will read runs on and bills for it. With a
/// reserved region the scroll region outlives the process as well: the shell
/// that comes back is confined to the top of the screen until something resets
/// it. Stop repainting under the same lock as the resize and progress
/// callbacks, then give back any reserved region before exiting.
///
/// Taking them replaces the default action, so the exit status is put back by
/// hand: the shell that started the review still sees it die of the signal it
/// sent. Give active Codex turns a bounded interval to stop before exiting.
fn exit_on_interrupt(display: Option<Arc<std::sync::Mutex<ProgressState>>>) {
    // Tokio broadcasts each signal to every listener. A duplicate listener
    // would mistake the first interrupt for a second, emergency interrupt.
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        for kind in [
            SignalKind::interrupt(),
            SignalKind::terminate(),
            SignalKind::hangup(),
        ] {
            if let Err(e) = listen_for_interrupt(kind, INTERRUPT.clone(), display.clone()) {
                warn!("An interrupted review cannot stop the CLIs it spawned: {e}");
            }
        }
    });
}

// Session cleanup can block on disk and progress can block on stderr.
// Give both a chance to finish within one shared exit deadline.
async fn emergency_cleanup(
    remove_files: impl FnOnce() + Send + 'static,
    restore_display: impl FnOnce() + Send + 'static,
) {
    let files = tokio::task::spawn_blocking(remove_files);
    let display = tokio::task::spawn_blocking(restore_display);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), async {
        tokio::join!(files, display)
    })
    .await;
}

fn listen_for_interrupt(
    kind: SignalKind,
    pending: tokio::sync::watch::Sender<Option<Interrupt>>,
    display: Option<Arc<std::sync::Mutex<ProgressState>>>,
) -> std::io::Result<()> {
    let mut signalled = signal(kind)?;
    let code = 128 + kind.as_raw_value();
    tokio::spawn(async move {
        while signalled.recv().await.is_some() {
            if !pending.send_if_modified(|current| {
                if current.is_some() {
                    return false;
                }
                *current = Some(Interrupt {
                    code,
                    display: display.clone(),
                });
                true
            }) {
                sashiko::ai::cli_common::shutdown_live_groups();
                let first = pending.borrow().clone();
                emergency_cleanup(
                    || {
                        sashiko::ai::claude_cli::remove_session_files();
                        sashiko::toolbox::tla::cleanup_live_tempdirs();
                    },
                    move || {
                        if let Some(first) = first {
                            first.finish_display();
                        }
                    },
                )
                .await;
                std::process::exit(code);
            }
        }
    });
    Ok(())
}

/// Writes what `paint` produces to stderr, in one write.
///
/// The one place that knows the display draws on stderr. A whole frame in a
/// single write also arrives whole: every write to stderr takes the same lock
/// inside std, so nothing of the log can land between the cursor being saved and
/// restored and be written into the reserved lines.
fn on_stderr(
    state: &mut ProgressState,
    paint: impl FnOnce(&mut ProgressState, &mut Buffer) -> std::io::Result<()>,
) {
    let stderr = BufferWriter::stderr(state.color_choice);
    let mut frame = stderr.buffer();
    if paint(state, &mut frame).is_ok() {
        let _ = stderr.print(&frame);
    }
}

/// Describes what a patch is doing. `with_turns` adds the turn counter, which
/// changes on every model call and so is only of use to a display that draws
/// over what it said last.
fn status_label(project: ReviewProfile, p: &PatchState, with_turns: bool) -> String {
    match &p.status {
        PatchStatus::Queued => "Queued".to_string(),
        PatchStatus::PreScreening => "Pre-screening guides...".to_string(),
        PatchStatus::Planning => "Planning stages...".to_string(),
        PatchStatus::Reviewing => {
            if p.active_stages.is_empty() {
                "Reviewing...".to_string()
            } else {
                // A repainting frame leads with the busiest stage, the turn
                // counter beside it saying why that one. Dropping the counter has
                // to drop that order with it: a stage overtaking another would
                // otherwise change the line for a reason the reader cannot see,
                // and an appending display would say the whole line again. Where
                // the counter is hidden, and among stages tied on it, the set's
                // own order decides, which changes only when the set does.
                let busiest = |stage: &String| {
                    let turns = p.active_stage_turns.get(stage).copied().unwrap_or(0);
                    std::cmp::Reverse(if with_turns { turns } else { 0 })
                };
                let top_stage = p
                    .active_stages
                    .iter()
                    .min_by_key(|stage| busiest(stage))
                    .expect("a stage, the set is not empty");
                let top_turn = p.active_stage_turns.get(top_stage).copied().unwrap_or(0);
                let stage_name = stage_short_name(project, top_stage);
                let stage_str = if with_turns && top_turn > 0 {
                    format!("{} (turn {})", stage_name, top_turn)
                } else {
                    stage_name.to_string()
                };

                if p.active_stages.len() > 1 {
                    format!("{} (+{} stages)", stage_str, p.active_stages.len() - 1)
                } else {
                    stage_str
                }
            }
        }
        PatchStatus::Finished => "Finished".to_string(),
        PatchStatus::Failed => "Incomplete".to_string(),
    }
}

/// Appends a line per patch whenever its status changes, without moving the
/// cursor.
///
/// Nothing is erased or overwritten, so the output survives a terminal that
/// cannot be drawn over, and survives being redirected: no escape sequences, and
/// no frame a later repaint would have to find again. The overall bar and the
/// turn counter are dropped, both being things only a repainting display can
/// show without a line per change.
fn paint_progress_plain(
    state: &mut ProgressState,
    out: &mut impl WriteColor,
) -> std::io::Result<()> {
    for (&idx, p) in &state.patches {
        let label = status_label(state.project, p, false);
        if state.last_status.get(&idx) == Some(&label) {
            continue;
        }
        state.last_status.insert(idx, label.clone());
        writeln!(out, "      [Patch {}] {} | {}", idx, p.subject, label)?;
    }
    if let Some(ref d) = state.design {
        let label = status_label(state.project, d, false);
        if state.last_design_status.as_ref() != Some(&label) {
            state.last_design_status = Some(label.clone());
            writeln!(out, "      [Design] {} | {}", d.subject, label)?;
        }
    }

    out.flush()
}

/// Whether `wanted` lines are worth taking out of a screen of `rows`.
///
/// The display is there to be glanced at while a review's own output scrolls
/// past it, so it may have at most three quarters of the screen. Thirty patches
/// on a twenty-four line terminal would otherwise leave nothing to scroll in,
/// and the reader watching a display instead of a review.
fn worth_reserving(wanted: usize, rows: usize) -> bool {
    wanted * 4 <= rows * 3
}

/// Reserves `wanted` lines at the foot of the screen for the display.
///
/// Scrolls up to make room, then confines scrolling to everything above the lines
/// it took with DECSTBM, so ordinary output can never reach them.
///
/// The room is scrolled for at the foot of the screen, which is the only place a
/// newline is certain to scroll rather than to step onto a line that is already
/// free: every line taken comes from somewhere.
///
/// Leaves the cursor at the top of the screen, because DECSTBM homes it and the
/// form that gives the margins back homes it too. Nothing here puts it back,
/// since there is nowhere safe to put it back to while the margins are moving;
/// the caller parks it on the last line of the region once they are settled.
///
/// Run for every frame rather than only where the geometry changed, so it has to
/// be safe against margins it has already set, which it is: the escapes say the
/// same thing again and no room is asked for twice.
///
/// Asked for only where those lines are worth taking, so the caller has already
/// left something to scroll in.
fn reserve_progress_region(
    state: &mut ProgressState,
    out: &mut impl WriteColor,
    wanted: usize,
) -> std::io::Result<()> {
    // Hand back whatever is held first, so the newlines below scroll the whole
    // screen rather than the part above a region, and so the lines held are the
    // only thing this has to be right about.
    write!(out, "\x1b[r")?;

    // Room for the lines not held yet, scrolled for at the foot of the screen,
    // where a newline can only scroll: every line taken comes from somewhere.
    let room = wanted.saturating_sub(state.reserved);
    write!(out, "\x1b[{};1H", state.terminal_rows)?;
    for _ in 0..room {
        writeln!(out)?;
    }

    let split = state.terminal_rows - wanted;
    write!(out, "\x1b[1;{split}r")?;

    state.reserved = wanted;
    state.region_rows = state.terminal_rows;
    Ok(())
}

/// What the display leaves on screen when it gives its region back.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RegionExit {
    /// Erase the frame. The display has outgrown the screen and carries on a
    /// line at a time from here, so the frame it drew is not its last word.
    Erased,
    /// Keep the frame and step past it. The review is over and that frame is
    /// what it ended up saying, so whatever prints next belongs below it.
    Kept,
}

/// Gives the screen back: scrolling returns to the whole screen, and `exit` says
/// what becomes of the frame the display drew in it.
///
/// An `Erased` release clears the lines it held and leaves the cursor where the
/// output had reached, so whatever prints next carries on from there rather than
/// from below lines that are no longer the display's. It says so whether or not
/// lines are currently held: a region left set is the one piece of this display
/// that outlives the process, and a resize can leave the count of held lines
/// behind.
///
/// A `Kept` release leaves the frame where it is and steps below it instead, and
/// is the one that says nothing at all where nothing is held, because the escape
/// that hands the margins back homes the cursor.
fn release_progress_region(
    state: &mut ProgressState,
    out: &mut impl WriteColor,
    exit: RegionExit,
) -> std::io::Result<()> {
    if !state.reservation_capable {
        return Ok(());
    }

    if exit == RegionExit::Kept {
        // Nothing held, nothing said. Giving margins back that were already given
        // back is not free: DECSTBM homes the cursor, so a reset with no region
        // behind it sends the report to the top of the screen and over the log
        // that is already there. This is called twice by design — once when the
        // review says it is complete, once on the way out for the paths that
        // never get there — and the second call is exactly that case.
        if state.reserved == 0 {
            state.finished = true;
            return Ok(());
        }

        // Margins back first, which homes the cursor, then down to the last line
        // the display held — the overall bar — and one line past it. No save and
        // no restore: a restore here would put the cursor back inside the rows
        // the frame occupies, which is what printed the report over them.
        write!(out, "\x1b[r")?;
        write!(out, "\x1b[{};1H", state.terminal_rows)?;
        writeln!(out)?;
        state.reserved = 0;
        state.finished = true;
        return out.flush();
    }

    // Only the lines this display holds are cleared, and only while it still
    // knows which rows those are. A screen resized since the region was placed
    // does not: clearing the last `reserved` rows of a screen that has shrunk
    // below that count would clear all of it, rows that were never the
    // display's. The margins still go back, and the stale frame scrolls away.
    let held = if state.region_rows == state.terminal_rows {
        state.reserved
    } else {
        0
    };

    write!(out, "\x1b7")?;
    let top = state.terminal_rows.saturating_sub(held) + 1;
    for row in top..=state.terminal_rows {
        write!(out, "\x1b[{row};1H\x1b[2K")?;
    }
    write!(out, "\x1b[r\x1b8")?;

    state.reserved = 0;
    out.flush()
}

/// Paints one frame into `out`, erasing the frame before it.
///
/// Every byte the display produces goes here, stderr included, so what a frame
/// is can be asked of a buffer rather than of a terminal. Nothing in this
/// function knows which stream it draws on.
fn paint_progress(state: &mut ProgressState, out: &mut impl WriteColor) -> std::io::Result<()> {
    if state.finished {
        return Ok(());
    }

    // One line per patch, an optional series design row, and one for the
    // overall bar. Reserving happens once, and again when that count changes.
    let wanted = state.patches.len() + usize::from(state.design.is_some()) + 1;
    if !state.reservation_capable || !worth_reserving(wanted, state.terminal_rows) {
        // A display that has outgrown the screen was holding a region until now,
        // and hands it back on the way to saying its piece a line at a time.
        if state.reserved > 0 {
            release_progress_region(state, out, RegionExit::Erased)?;
        }
        return paint_progress_plain(state, out);
    }

    // Asserted on every frame, not only when the count of lines or the height of
    // the screen changes. Anything can give the margins back without saying so:
    // tmux redrawing a pane, another program, a stray reset. A frame that took
    // the last one on trust would then paint its lines into a screen that
    // scrolls them away.
    reserve_progress_region(state, out, wanted)?;

    let mut lines_printed = 0;
    let limit = state.terminal_width.saturating_sub(5);

    let top = state.terminal_rows.saturating_sub(state.reserved) + 1;

    for (&idx, p) in &state.patches {
        paint_progress_row(
            state.project,
            &format!("      [Patch {}] ", idx),
            p,
            top + lines_printed,
            limit,
            out,
        )?;
        lines_printed += 1;
    }
    if let Some(ref d) = state.design {
        paint_progress_row(
            state.project,
            "      [Design]  ",
            d,
            top + lines_printed,
            limit,
            out,
        )?;
        lines_printed += 1;
    }

    let total_patches = state.patches.len() + usize::from(state.design.is_some());
    if total_patches > 0 {
        let total_stages: usize = state
            .patches
            .values()
            .chain(state.design.iter())
            .map(|p| patch_stage_total(state.project, p))
            .sum();
        let completed_stages: usize = state
            .patches
            .values()
            .chain(state.design.iter())
            .map(|p| p.completed_stages)
            .sum();
        let width = 20;
        let (display_completed_stages, percent, filled) =
            calculate_progress_metrics(total_stages, completed_stages, width);

        write!(out, "\x1b[{};1H\x1b[2K", top + lines_printed)?;
        let mut tw = TruncatingWriter::new(limit);
        let _ = tw.write_segment(out, "Overall: [", None, true);

        let filled_bar = "█".repeat(filled);
        let _ = tw.write_segment(out, &filled_bar, Some(Color::Green), false);

        let empty_bar = "░".repeat(width.saturating_sub(filled));
        let _ = tw.write_segment(out, &empty_bar, None, false);

        let _ = tw.write_segment(out, "] ", None, true);

        let stats = format!(
            "{}% | {}/{} stages | {} turns",
            percent, display_completed_stages, total_stages, state.total_turns
        );
        let _ = tw.write_segment(out, &stats, None, false);
    }

    // The last line of the region, which is where ordinary output carries on
    // from. Parked outright rather than saved and restored: a restore puts the
    // cursor back where it was, and where it was can be outside the region a
    // resize has just moved, which leaves every log record overwriting the same
    // row with no way back. The column is lost with it, so a record written
    // without a newline would be overwritten; the log writes whole lines.
    //
    // On a screen with room to spare this pulls the log down to meet the display
    // and leaves a blank band above it until the output scrolls that away, which
    // is the price of not knowing the row the log had reached.
    write!(
        out,
        "\x1b[{split};1H",
        split = state.terminal_rows - state.reserved
    )?;
    out.flush()
}

fn paint_progress_row(
    project: ReviewProfile,
    prefix: &str,
    p: &PatchState,
    row: usize,
    limit: usize,
    out: &mut impl WriteColor,
) -> std::io::Result<()> {
    write!(out, "\x1b[{row};1H\x1b[2K")?;
    let status_str = status_label(project, p, true);

    let fixed_overhead = prefix.chars().count() + 3; // prefix + " | "
    let status_len = status_str.chars().count();
    let available_for_subject = limit
        .saturating_sub(fixed_overhead)
        .saturating_sub(status_len);

    let target_subject_width = 30;
    let subject_width = std::cmp::min(target_subject_width, available_for_subject);

    let mut subject_padded = if p.subject.chars().count() > subject_width {
        if subject_width > 3 {
            let taken: String = p.subject.chars().take(subject_width - 3).collect();
            format!("{}...", taken.trim_end())
        } else {
            "...".to_string()
        }
    } else {
        p.subject.clone()
    };

    let padding_chars = subject_width.saturating_sub(subject_padded.chars().count());
    if padding_chars > 0 {
        subject_padded.push_str(&" ".repeat(padding_chars));
    }

    let mut tw = TruncatingWriter::new(limit);
    let _ = tw.write_segment(out, prefix, None, false);
    let _ = tw.write_segment(out, &subject_padded, None, false);
    let _ = tw.write_segment(out, " | ", None, false);

    let (status_color, status_bold) = match &p.status {
        PatchStatus::Queued => (None, false),
        PatchStatus::PreScreening | PatchStatus::Planning => (Some(Color::Cyan), false),
        PatchStatus::Reviewing => (Some(Color::Cyan), true),
        PatchStatus::Finished => (Some(Color::Green), true),
        PatchStatus::Failed => (Some(Color::Red), true),
    };
    let _ = tw.write_segment(out, &status_str, status_color, status_bold);
    Ok(())
}

/// Stages this patch will have run by the time it is finished.
///
/// The pre-screen and the planner are added as they start, since whether they
/// run is not knowable in advance. The rest are whatever the fan-out resolved
/// to, plus the consolidation stages that always follow; before it resolves,
/// assume every stage, which is where a review with no `--stages` and a generous
/// planner ends up anyway.
fn patch_stage_total(project: ReviewProfile, p: &PatchState) -> usize {
    // Once a patch is done, what it ran is all it was ever going to run. The
    // workflow leaves by an early exit whenever a stage empties the concern
    // list, and the consolidation stages after that point never run, though
    // planned_stages counted them. Whatever else went unrun, a failed stage
    // under BestEffort say, is settled here too.
    if matches!(p.status, PatchStatus::Finished | PatchStatus::Failed) {
        return p.completed_stages;
    }

    let planned = if p.planned_stages.is_empty() {
        sashiko::workflows::default_stage_count(project)
    } else {
        p.planned_stages.len()
    };

    p.preliminary_stages + planned
}

fn calculate_progress_metrics(
    total_stages: usize,
    completed_stages: usize,
    width: usize,
) -> (usize, usize, usize) {
    if total_stages == 0 {
        return (0, 0, 0);
    }

    let display_completed_stages = completed_stages.min(total_stages);
    let percent = display_completed_stages.saturating_mul(100) / total_stages;
    let filled = (display_completed_stages.saturating_mul(width) / total_stages).min(width);

    (display_completed_stages, percent, filled)
}

#[allow(clippy::too_many_arguments)]
async fn handle_review_command(
    project: ReviewProfile,
    input: String,
    baseline: Option<String>,
    mut settings: Settings,
    report_preexisting: bool,
    related_preexisting: RelatedPreexistingMode,
    custom_prompt: Option<String>,
    prompts: PathBuf,
    format: OutputFormat,
    agent: bool,
    color: ColorMode,
) -> Result<(), Box<dyn std::error::Error>> {
    // The report goes to stdout and the progress display to stderr, and what one
    // of them can do says nothing about the other. TERM describes the terminal
    // rather than either stream, so both are asked against the one description.
    let terminal = terminfo::Database::from_env().ok();
    let report = OutputStream::detect(color, &std::io::stdout(), terminal.as_ref());
    let display = OutputStream::detect(color, &std::io::stderr(), terminal.as_ref());

    let repo_path = current_git_toplevel()?;
    sashiko::ai::validate_provider_credentials(&settings.ai)?;

    // The repository a local review works in: the checkout it was run in, which
    // no settings file can name. The command-line overrides were merged onto
    // these settings before dispatch.
    settings.git.repository_path = repo_path.to_string_lossy().into_owned();

    if let ReviewProfile::Project(project) = project
        && sashiko::maintainers::get_global_maintainers().is_none()
    {
        let idx = sashiko::maintainers::MaintainersIndex::load_for_project(project, &repo_path);
        if idx.is_ready_for_reconcile() {
            sashiko::maintainers::init_global_maintainers(idx);
        }
    }
    eprintln!("Reviewing: {}", input);
    eprintln!("Using prompts: {}", prompts.display());

    if sashiko::git_ops::is_dirty(&repo_path)
        .await
        .unwrap_or(false)
    {
        eprint_colored(display.color, Color::Yellow, "WARNING:")?;
        if project == ReviewProfile::Gnome {
            eprintln!(" The review only reads commits. It skips uncommitted changes.");
        } else {
            eprintln!(
                " Working directory is dirty. The review reads commits only, so uncommitted changes are not reviewed; local_exec (if enabled) builds the working tree and does see them."
            );
        }
        if !agent && std::io::stdin().is_terminal() {
            eprint!("Do you want to proceed? [y/N]: ");
            std::io::stderr().flush()?;
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            let trimmed = input.trim().to_lowercase();
            if trimmed != "y" && trimmed != "yes" {
                eprintln!("Aborted.");
                return Ok(());
            }
        }
    }

    let progress_state = std::sync::Arc::new(std::sync::Mutex::new(ProgressState {
        project,
        patches: std::collections::BTreeMap::new(),
        design: None,
        total_turns: 0,
        last_status: std::collections::BTreeMap::new(),
        last_design_status: None,
        terminal_width: display.size.1,
        terminal_rows: display.size.0,
        color_choice: display.color,
        reservation_capable: display.reservation_capable,
        reserved: 0,
        region_rows: 0,
        finished: false,
    }));

    let progress_state_clone = progress_state.clone();
    let progress = move |event: ProgressEvent| {
        let mut s = progress_state_clone.lock().unwrap();
        match event {
            ProgressEvent::ResolvingInput { .. } => {}
            ProgressEvent::ResolvedCommits { commits } => {
                for commit in commits {
                    s.patches.insert(
                        commit.index,
                        PatchState {
                            index: commit.index,
                            subject: commit.subject.clone(),
                            status: PatchStatus::Queued,
                            planned_stages: Vec::new(),
                            active_stages: std::collections::BTreeSet::new(),
                            completed_stages: 0,
                            active_stage_turns: std::collections::HashMap::new(),
                            preliminary_stages: 0,
                        },
                    );
                }
            }
            ProgressEvent::BaselineResolved { rev, sha } => {
                eprintln!("Baseline: {} ({})", rev, sha);
            }
            ProgressEvent::CurrentTreeReady { .. } => {}
            ProgressEvent::WorktreeCreated { path } => {
                eprintln!("Created temporary worktree at {}", path.display());
            }
            ProgressEvent::ApplyingPatch {
                index,
                total,
                subject,
            } => {
                eprintln!("   Applying patch {}/{}: {}", index, total, subject);
            }
            ProgressEvent::PatchApplied { index } => {
                eprintln!("   Applied patch {}", index);
            }
            ProgressEvent::PatchFailed { index, error } => {
                eprintln!("   Failed to apply patch {}: {}", index, error);
            }
            ProgressEvent::AiReviewStarted { patches } => {
                eprintln!(
                    "Running review for {} patch{}",
                    patches,
                    if patches == 1 { "" } else { "es" }
                );

                // The first frame, drawn before any stage has started. Every
                // patch is known and queued by now, and the work between here
                // and the first stage — a provider each, a cache to open, a git
                // call per patch — is time the display would otherwise spend
                // blank, with the count it is about to report already settled.
                render_progress(&mut s);
            }
            ProgressEvent::AiReviewPreScreenStarted { patch_index } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.status = PatchStatus::PreScreening;
                    p.preliminary_stages += 1;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::AiReviewPlanningStarted { patch_index } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.status = PatchStatus::Planning;
                    p.preliminary_stages += 1;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::AiReviewPlanReady {
                patch_index,
                planned_stages,
            } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.status = PatchStatus::Reviewing;
                    p.planned_stages = planned_stages;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::AiReviewStageStarted { patch_index, stage } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.status = PatchStatus::Reviewing;
                    p.active_stages.insert(stage);
                    render_progress(&mut s);
                }
            }
            ProgressEvent::AiReviewStageTurn {
                patch_index,
                stage,
                turn,
                ..
            } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.active_stage_turns.insert(stage, turn);
                }
                s.total_turns += 1;
                render_progress(&mut s);
            }
            ProgressEvent::AiReviewStageFinished { patch_index, stage } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.active_stages.remove(&stage);
                    p.active_stage_turns.remove(&stage);
                    p.completed_stages += 1;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::AiReviewAttempt {
                patch_index: _,
                attempt,
                max_attempts,
            } => {
                if attempt > 1 {
                    // Let's just log this since we don't want stdout/stderr output to disrupt the rewrite loop
                    info!("AI review retry (attempt {}/{})", attempt, max_attempts);
                }
            }
            ProgressEvent::AiReviewFinished { patch_index } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.status = PatchStatus::Finished;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::AiReviewFailed { patch_index } => {
                if let Some(p) = s.patches.get_mut(&patch_index) {
                    p.status = PatchStatus::Failed;
                    p.active_stages.clear();
                    p.active_stage_turns.clear();
                    render_progress(&mut s);
                }
            }
            ProgressEvent::DesignReviewQueued { subject } => {
                s.design = Some(PatchState {
                    index: 0,
                    subject,
                    status: PatchStatus::Queued,
                    planned_stages: sashiko::workflows::design_assessment::DESIGN_STAGE_NAMES
                        .iter()
                        .map(|n| (*n).to_string())
                        .collect(),
                    active_stages: std::collections::BTreeSet::new(),
                    completed_stages: 0,
                    active_stage_turns: std::collections::HashMap::new(),
                    preliminary_stages: 0,
                });
            }
            ProgressEvent::DesignReviewAttempt {
                attempt,
                max_attempts,
            } => {
                if attempt > 1 {
                    info!(
                        "Series design assessment retry (attempt {}/{})",
                        attempt, max_attempts
                    );
                    if let Some(ref mut d) = s.design {
                        d.status = PatchStatus::Queued;
                        d.active_stages.clear();
                        d.active_stage_turns.clear();
                        d.completed_stages = 0;
                    }
                    render_progress(&mut s);
                }
            }
            ProgressEvent::DesignReviewStageStarted { stage } => {
                if let Some(ref mut d) = s.design {
                    d.status = PatchStatus::Reviewing;
                    d.active_stages.insert(stage);
                    render_progress(&mut s);
                }
            }
            ProgressEvent::DesignReviewStageTurn { stage, turn, .. } => {
                if let Some(ref mut d) = s.design {
                    d.active_stage_turns.insert(stage, turn);
                }
                s.total_turns += 1;
                render_progress(&mut s);
            }
            ProgressEvent::DesignReviewStageFinished { stage } => {
                if let Some(ref mut d) = s.design {
                    d.active_stages.remove(&stage);
                    d.active_stage_turns.remove(&stage);
                    d.completed_stages += 1;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::DesignReviewFinished => {
                if let Some(ref mut d) = s.design {
                    d.status = PatchStatus::Finished;
                    render_progress(&mut s);
                }
            }
            ProgressEvent::DesignReviewFailed => {
                if let Some(ref mut d) = s.design {
                    d.status = PatchStatus::Failed;
                    d.active_stages.clear();
                    d.active_stage_turns.clear();
                    render_progress(&mut s);
                }
            }
            ProgressEvent::ReviewComplete { partial } => {
                // The region goes back before this prints, and the frame it was
                // holding stays: it is the review's final state, a hundred per
                // cent of the stages it ran. So this line, and the report after
                // it, start below the frame instead of inside it or over it.
                finish_progress(&mut s);
                eprintln!("Review {}", if partial { "incomplete" } else { "complete" });
                let any_stage_completed = s.patches.values().any(|p| p.completed_stages > 0)
                    || s.design.as_ref().is_some_and(|d| d.completed_stages > 0);
                if partial && cfg!(feature = "cache") && any_stage_completed {
                    eprintln!(
                        "Run it again with --resume to continue from the answers it recorded"
                    );
                }
            }
        }
    };

    if display.reservation_capable {
        release_region_on_panic();
    }
    exit_on_interrupt(display.reservation_capable.then(|| progress_state.clone()));

    // Only a display that draws again has a size to be wrong about: appended
    // lines are never drawn twice.
    let resize = if display.reservation_capable {
        watch_for_resize(progress_state.clone(), std::io::stderr(), render_progress)
    } else {
        None
    };

    let result = run_git_review(
        repo_path,
        input.clone(),
        ReviewOptions {
            project,
            baseline,
            prompts,
            custom_prompt,
            agent,
            report_preexisting,
            related_preexisting,
        },
        &settings,
        Some(&progress),
    )
    .await;

    if let Some(mut resize) = resize {
        // Asked to stop, and waited for. A repaint already past its await and
        // waiting on the display's lock has nowhere to be cancelled, so without
        // the wait it can take the screen again after it has been given back, and
        // leave the terminal scrolling inside a region nothing owns.
        resize.shutdown().await;
    }

    // Before anything else prints, and before a failed review carries its error
    // out of here: the report is ordinary output, and the screen has to be whole
    // again for it either way.
    tokio::task::spawn_blocking(move || finish_progress(&mut progress_state.lock().unwrap()))
        .await?;
    let result = Arc::new(result?);
    let printable = Arc::clone(&result);
    let color = report.color;
    publish_stdout(move || {
        if agent {
            print_json_report(&format_agent_review_output(&printable))?;
        } else {
            match format {
                OutputFormat::Json => print_json_report(printable.as_ref())?,
                OutputFormat::Text => {
                    print_review_result(&printable, &input, color, report_preexisting)?;
                }
            }
        }
        Ok(())
    })
    .await?;

    if result_is_incomplete(&result) {
        exit_dropping_sessions(3).await;
    }
    if result_has_high_or_critical_findings(&result) {
        exit_dropping_sessions(1).await;
    }

    Ok(())
}

#[cfg(feature = "server")]
#[allow(clippy::too_many_arguments)]
async fn handle_benchmark_command(
    project: ProjectId,
    file: PathBuf,
    repo: Option<String>,
    db: Option<PathBuf>,
    output_dir: PathBuf,
    analyze_only: bool,
    concurrency: Option<usize>,
    report_preexisting: bool,
    prompts: PathBuf,
    settings_path: Option<PathBuf>,
    ignore_file_docs: bool,
    settings: Settings,
    format: OutputFormat,
    color: ColorMode,
) -> Result<(), Box<dyn std::error::Error>> {
    let terminal = terminfo::Database::from_env().ok();
    let out_stream = OutputStream::detect(color, &std::io::stdout(), terminal.as_ref());

    exit_on_interrupt(None);
    let report = sashiko::benchmark::run_benchmark(
        sashiko::benchmark::BenchmarkOptions {
            project,
            file,
            repo,
            db,
            output_dir: Some(output_dir),
            analyze_only,
            concurrency,
            report_preexisting,
            prompts,
            settings_path,
            ignore_file_docs,
        },
        settings,
    )
    .await?;

    publish_stdout(move || {
        match format {
            OutputFormat::Json => print_json_report(&report)?,
            OutputFormat::Text => print_benchmark_report(&report, out_stream.color)?,
        }
        Ok(())
    })
    .await?;

    Ok(())
}

#[cfg(feature = "server")]
fn print_benchmark_report(
    report: &sashiko::benchmark::BenchmarkRunReport,
    color_choice: ColorChoice,
) -> std::io::Result<()> {
    let mut stdout = StandardStream::stdout(color_choice);
    write_benchmark_report(&mut stdout, report)
}

#[cfg(feature = "server")]
fn write_benchmark_report(
    out: &mut impl WriteColor,
    report: &sashiko::benchmark::BenchmarkRunReport,
) -> std::io::Result<()> {
    let meta = &report.metadata;
    let sum = &report.summary;

    writeln!(out)?;
    write_bold(out, "=== Benchmark Summary (")?;
    write_colored(out, Color::Cyan, &meta.run_id)?;
    write_bold(out, ") ===\n")?;
    writeln!(
        out,
        "Suite:          {} ({} entries across {} unique commits)",
        meta.benchmark_file, meta.total_entries, meta.unique_commits
    )?;
    writeln!(
        out,
        "Model:          {}/{} (effort: {}, concurrency: {})",
        meta.ai_provider,
        meta.model,
        meta.effort.as_deref().unwrap_or("default"),
        meta.concurrency
    )?;
    writeln!(
        out,
        "Sashiko:        v{} ({}{}, prompts: {})",
        meta.sashiko_version,
        meta.sashiko_git_sha,
        if meta.sashiko_git_dirty { "-dirty" } else { "" },
        meta.prompts_git_hash
    )?;
    writeln!(out, "Wall Clock:     {}s", meta.wall_clock_secs)?;

    let denom = sum.evaluated_entries.max(1) as f64;
    let partial_pct = (sum.partially_detected as f64 / denom) * 100.0;
    let missed_pct = (sum.missed as f64 / denom) * 100.0;

    writeln!(out, "\nDetection Accuracy:")?;
    write!(out, "  Detected:           ")?;
    write_colored(
        out,
        Color::Green,
        &format!(
            "{}/{} ({:.1}%)",
            sum.detected, sum.evaluated_entries, sum.exact_detection_rate_pct
        ),
    )?;
    writeln!(out)?;
    write!(out, "  Partially Detected: ")?;
    write_colored(
        out,
        Color::Yellow,
        &format!(
            "{}/{} ({:.1}%)",
            sum.partially_detected, sum.evaluated_entries, partial_pct
        ),
    )?;
    writeln!(out)?;
    write!(out, "  Missed:             ")?;
    write_colored(
        out,
        if sum.missed > 0 {
            Color::Red
        } else {
            Color::Green
        },
        &format!(
            "{}/{} ({:.1}%)",
            sum.missed, sum.evaluated_entries, missed_pct
        ),
    )?;
    writeln!(out)?;
    write!(out, "  Total Detection:    ")?;
    write_bold(
        out,
        &format!(
            "{}/{} ({:.1}%)\n",
            sum.detected + sum.partially_detected,
            sum.evaluated_entries,
            sum.total_detection_rate_pct
        ),
    )?;
    if sum.attribution_expected_entries > 0 {
        write!(out, "  Attribution Acc:    ")?;
        write_bold(
            out,
            &format!(
                "{}/{} ({:.1}%)\n",
                sum.attributed, sum.attribution_scored_entries, sum.attribution_rate_pct
            ),
        )?;
    }
    if sum.suppression_evaluated_entries > 0 {
        write!(out, "  FP Suppression:     ")?;
        write_bold(
            out,
            &format!(
                "{}/{} ({:.1}%)\n",
                sum.suppressed,
                sum.suppression_evaluated_entries,
                sum.false_positive_suppression_rate_pct
            ),
        )?;
    }

    if sum.missed > 0 {
        writeln!(out, "\nMiss Diagnosis:")?;
        writeln!(
            out,
            "  Not raised by any stage:        {}",
            sum.missed_not_raised
        )?;
        writeln!(
            out,
            "  Raised then wrongly dismissed:  {}",
            sum.missed_wrongly_dismissed
        )?;
        if !sum.false_dismissals_by_stage.is_empty() {
            let stages: Vec<String> = sum
                .false_dismissals_by_stage
                .iter()
                .map(|(s, c)| format!("{s}: {c}"))
                .collect();
            writeln!(
                out,
                "    Dismissing stages:            {}",
                stages.join(", ")
            )?;
        }
        if sum.missed_preexisting_filtered > 0 {
            writeln!(
                out,
                "  Filtered as pre-existing:       {}",
                sum.missed_preexisting_filtered
            )?;
        }
        if sum.missed_review_failed > 0 {
            writeln!(
                out,
                "  Review failed or missing:       {}",
                sum.missed_review_failed
            )?;
        }
    }

    writeln!(out, "\nPrecision & Finding Breakdown (Unique Commits):")?;
    writeln!(
        out,
        "  Patch Findings:        {} ({:.2}/commit) | Pre-existing Findings: {}",
        sum.total_patch_findings, sum.avg_patch_findings_per_commit, sum.total_preexisting_findings
    )?;
    writeln!(
        out,
        "  Severity Breakdown:    Critical: {}, High: {}, Medium: {}, Low: {}",
        sum.findings_by_severity.critical,
        sum.findings_by_severity.high,
        sum.findings_by_severity.medium,
        sum.findings_by_severity.low
    )?;
    writeln!(
        out,
        "  Matched to Target:     {} | Unmatched Extra (Noise): {}",
        sum.matched_findings, sum.unmatched_extra_findings
    )?;
    writeln!(
        out,
        "  Clean Target-Only:     {}/{} reviewed commits",
        sum.clean_target_only_commits, sum.reviewed_commits
    )?;
    writeln!(
        out,
        "  Stage Concerns:        {} raised / {} dismissed ({:.1}% converted)",
        sum.total_concerns_raised,
        sum.total_concerns_dismissed,
        sum.concern_to_finding_conversion_pct
    )?;

    writeln!(out, "\nResource Distributions (per reviewed commit):")?;
    writeln!(
        out,
        "  Tokens In:      total {:>9} | mean {:>8.1} | p50 {:>7} | p90 {:>7} | max {:>7} (cache {:.1}%)",
        sum.tokens_in.total,
        sum.tokens_in.mean,
        sum.tokens_in.p50,
        sum.tokens_in.p90,
        sum.tokens_in.max,
        sum.cache_hit_rate_pct
    )?;
    writeln!(
        out,
        "  Tokens Out:     total {:>9} | mean {:>8.1} | p50 {:>7} | p90 {:>7} | max {:>7}",
        sum.tokens_out.total,
        sum.tokens_out.mean,
        sum.tokens_out.p50,
        sum.tokens_out.p90,
        sum.tokens_out.max
    )?;
    writeln!(
        out,
        "  Turns:          total {:>9} | mean {:>8.1} | p50 {:>7} | p90 {:>7} | max {:>7}",
        sum.turns.total, sum.turns.mean, sum.turns.p50, sum.turns.p90, sum.turns.max
    )?;
    writeln!(
        out,
        "  Duration (s):   total {:>9} | mean {:>8.1} | p50 {:>7} | p90 {:>7} | max {:>7}",
        sum.duration_secs.total,
        sum.duration_secs.mean,
        sum.duration_secs.p50,
        sum.duration_secs.p90,
        sum.duration_secs.max
    )?;

    writeln!(out, "\nPreserved Run Artifacts:")?;
    write!(out, "  Database:     ")?;
    write_colored(out, Color::Cyan, &meta.database_path)?;
    writeln!(out)?;
    write!(out, "  JSON Report:  ")?;
    write_colored(out, Color::Cyan, &meta.results_json_path)?;
    writeln!(out, " (and benchmark_results.json)")?;
    write!(out, "  Summary MD:   ")?;
    write_colored(out, Color::Cyan, &meta.summary_md_path)?;
    writeln!(out)?;
    Ok(())
}

fn scan_repository(repo: Option<&Path>, settings: &Settings) -> Option<PathBuf> {
    repo.map(Path::to_path_buf)
        .or_else(|| current_git_toplevel().ok())
        .or_else(|| configured_repository(settings))
}

#[allow(clippy::too_many_arguments)]
async fn handle_scan_command(
    project: ProjectId,
    paths: Vec<PathBuf>,
    git_ref: Option<String>,
    repo_override: Option<PathBuf>,
    mut settings: Settings,
    concurrency: usize,
    max_files: usize,
    max_chunks: Option<usize>,
    exclude: Vec<String>,
    min_severity: sashiko::db::SeverityFloor,
    submit_bugs: bool,
    custom_prompt: Option<String>,
    prompts: PathBuf,
    format: OutputFormat,
    color: ColorMode,
) -> Result<(), Box<dyn std::error::Error>> {
    let terminal = terminfo::Database::from_env().ok();
    let report = OutputStream::detect(color, &std::io::stdout(), terminal.as_ref());

    #[cfg(not(feature = "server"))]
    if submit_bugs {
        return Err(
            "--submit-bugs requires a sashiko binary built with the 'server' feature enabled"
                .into(),
        );
    }

    if submit_bugs && settings.database.url.trim().is_empty() {
        return Err(
            "database.url must be configured in Settings.toml when --submit-bugs is enabled".into(),
        );
    }

    let Some(repo_path) = scan_repository(repo_override.as_deref(), &settings) else {
        return Err(
            "could not determine git repository path; pass --repo <PATH> or run inside a git checkout"
                .into(),
        );
    };
    settings.git.repository_path = repo_path.to_string_lossy().into_owned();
    sashiko::ai::validate_provider_credentials(&settings.ai)?;

    if sashiko::maintainers::get_global_maintainers().is_none() {
        let repo_for_maintainers = repo_path.clone();
        if let Ok(idx) = tokio::task::spawn_blocking(move || {
            sashiko::maintainers::MaintainersIndex::load_for_project(project, &repo_for_maintainers)
        })
        .await
            && idx.is_ready_for_reconcile()
        {
            sashiko::maintainers::init_global_maintainers(idx);
        }
    }

    let progress = move |event: sashiko::scan::ScanProgressEvent| match event {
        sashiko::scan::ScanProgressEvent::ResolvedTargets {
            target_sha,
            files_count,
            chunks_count,
        } => {
            eprintln!(
                "Scanning {} file(s) ({} chunk(s)) at {}...",
                files_count,
                chunks_count,
                &target_sha[..target_sha.len().min(12)]
            );
        }
        sashiko::scan::ScanProgressEvent::ChunkStarted {
            chunk_id,
            start_line,
            end_line,
            ..
        } => {
            eprintln!("  [Scan] {} (lines {}..{})", chunk_id, start_line, end_line);
        }
        sashiko::scan::ScanProgressEvent::ChunkStageStarted { chunk_id, stage } => {
            eprintln!("  [Scan] {} -> {}", chunk_id, stage);
        }
        sashiko::scan::ScanProgressEvent::ChunkFinished {
            chunk_id,
            findings_count,
            early_exited,
        } => {
            if early_exited {
                eprintln!("  [Scan] {} | Early exit (benign)", chunk_id);
            } else {
                eprintln!(
                    "  [Scan] {} | Finished ({} candidate finding(s))",
                    chunk_id, findings_count
                );
            }
        }
        sashiko::scan::ScanProgressEvent::ChunkFailed { chunk_id, error } => {
            eprintln!("  [Scan] {} | Failed: {}", chunk_id, error);
        }
        sashiko::scan::ScanProgressEvent::CandidateVerifyStarted {
            index,
            total,
            problem,
        } => {
            eprintln!("  [Verify] ({}/{}) {}", index, total, problem);
        }
        sashiko::scan::ScanProgressEvent::CandidateVerified {
            canonical_title,
            severity,
        } => {
            eprintln!("  [Verify] {} | Verified ({})", canonical_title, severity);
        }
        sashiko::scan::ScanProgressEvent::CandidateDiscarded { problem, reason } => {
            eprintln!("  [Verify] {} | Discarded ({})", problem, reason);
        }
        sashiko::scan::ScanProgressEvent::CandidateFailed { problem, error } => {
            eprintln!("  [BugPipeline] Failed to verify '{}': {}", problem, error);
        }
        sashiko::scan::ScanProgressEvent::BugSubmitted {
            canonical_title,
            bugid,
            is_duplicate,
        } => {
            if is_duplicate {
                eprintln!("  [BugRepo] Duplicate of {} ({})", bugid, canonical_title);
            } else {
                eprintln!("  [BugRepo] Opened {} ({})", bugid, canonical_title);
            }
        }
    };

    exit_on_interrupt(None);

    let summary = sashiko::scan::run_scan(
        sashiko::scan::ScanOptions {
            project,
            repo_path,
            paths,
            git_ref,
            concurrency,
            max_files,
            max_chunks,
            exclude,
            min_severity,
            submit_bugs,
            prompts,
            custom_prompt,
            stages: settings.review.stages.clone(),
            effort: settings.effective_effort(),
        },
        &settings,
        Some(&progress),
    )
    .await?;

    let code = scan_exit_code(&summary);
    publish_stdout(move || {
        match format {
            OutputFormat::Json => print_json_report(&summary)?,
            OutputFormat::Text => {
                let mut stdout = StandardStream::stdout(report.color);
                write_scan_result(&mut stdout, &summary)?;
            }
        }
        Ok(())
    })
    .await?;

    if code != 0 {
        exit_dropping_sessions(code).await;
    }

    Ok(())
}

#[cfg(feature = "server")]
#[allow(clippy::too_many_arguments)]
async fn handle_bugs_evaluate_security_command(
    project: ProjectId,
    bug: Option<String>,
    limit: usize,
    re_evaluate: bool,
    concurrency_override: Option<usize>,
    db_override: Option<PathBuf>,
    mut settings: Settings,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(db_path) = db_override {
        settings.database.url = db_path.to_string_lossy().into_owned();
    }
    if settings.database.url.trim().is_empty() {
        return Err(
            "[database] url must be set in Settings.toml or supplied via --db <PATH>".into(),
        );
    }

    let db = Arc::new(Database::new(&settings.database).await?);
    db.migrate().await?;

    let provider = sashiko::ai::create_provider(&settings)?;
    let concurrency = concurrency_override
        .unwrap_or(settings.linux_bug.concurrency)
        .max(1);
    let worker = sashiko::worker::bug_worker::BugWorker::new(
        db.clone(),
        provider,
        settings.git.repository_path.clone(),
    )
    .with_project(project)
    .with_settings(settings.linux_bug.clone())
    .with_effort(settings.effective_effort())
    .with_max_interactions(settings.ai.max_interactions);

    exit_on_interrupt(None);

    if let Some(bug_ref) = bug {
        let res = worker.evaluate_single_bug_security(&bug_ref).await;
        shutdown_providers().await;
        let (updated_bug, evaluation) = res?;
        publish_stdout(move || {
            match format {
                OutputFormat::Json => print_json_report(&serde_json::json!({
                    "bugid": updated_bug.bugid,
                    "title": updated_bug.problem(),
                    "lifecycle_status": updated_bug.lifecycle_status,
                    "security_evaluation": evaluation,
                }))?,
                OutputFormat::Text => {
                    let mut out = std::io::stdout().lock();
                    writeln!(
                        out,
                        "{}: {} {:.1} ({})",
                        updated_bug.bugid,
                        evaluation.qualitative_rating,
                        evaluation.score,
                        evaluation.security_class
                    )?;
                    if let Some(ref vec) = evaluation.cvss_vector {
                        writeln!(out, "  CVSS v4.0: {vec}")?;
                    }
                    if let (Some(v31_vec), Some(v31_score)) =
                        (&evaluation.cvss_v31_vector, evaluation.cvss_v31_score)
                    {
                        writeln!(out, "  CVSS v3.1: {v31_vec} ({v31_score:.1})")?;
                    }
                    writeln!(out, "  Summary:   {}", evaluation.summary)?;
                }
            }
            Ok(())
        })
        .await?;
        return Ok(());
    }

    let queued_for_reeval = if re_evaluate {
        let queue_cap = if limit == usize::MAX {
            None
        } else {
            Some(limit)
        };
        db.queue_bugs_for_security_reeval(queue_cap).await?
    } else {
        0
    };

    let (succeeded, failed) = worker
        .evaluate_bugs_security_batch(limit, concurrency)
        .await;
    shutdown_providers().await;
    publish_stdout(move || {
        match format {
            OutputFormat::Json => print_json_report(&serde_json::json!({
                "queued_for_reevaluation": queued_for_reeval,
                "succeeded": succeeded,
                "failed": failed,
            }))?,
            OutputFormat::Text => {
                let mut out = std::io::stdout().lock();
                if re_evaluate {
                    writeln!(
                        out,
                        "Queued {queued_for_reeval} bug(s) for security re-evaluation."
                    )?;
                }
                writeln!(
                    out,
                    "Security evaluation complete: {succeeded} succeeded, {failed} failed."
                )?;
            }
        }
        Ok(())
    })
    .await?;

    if failed > 0 && succeeded == 0 {
        return Err(format!("all {failed} security evaluation(s) failed").into());
    }
    Ok(())
}

fn scan_exit_code(summary: &sashiko::scan::ScanSummary) -> i32 {
    if summary.chunks_failed > 0 || summary.candidates_failed > 0 {
        3
    } else if !summary.findings.is_empty() {
        1
    } else {
        0
    }
}

fn clean_scan_message(min_severity: Option<sashiko::db::SeverityFloor>) -> &'static str {
    match min_severity {
        None | Some(sashiko::db::SeverityFloor::High) => "\nNo High or Critical defects found.\n",
        Some(sashiko::db::SeverityFloor::Medium) => {
            "\nNo Medium, High, or Critical defects found.\n"
        }
        Some(sashiko::db::SeverityFloor::Critical) => "\nNo Critical defects found.\n",
        Some(sashiko::db::SeverityFloor::Low) => "\nNo verified defects found.\n",
    }
}

fn write_scan_result(
    out: &mut impl WriteColor,
    summary: &sashiko::scan::ScanSummary,
) -> std::io::Result<()> {
    let candidate_failures_suffix = if summary.candidates_failed > 0 {
        format!(
            ", {} candidate verification(s) failed",
            summary.candidates_failed
        )
    } else {
        String::new()
    };
    writeln!(
        out,
        "\nScan Summary ({}): {} file(s), {} chunk(s) ({} analyzed, {} early-exited, {} failed{})",
        &summary.target_sha[..summary.target_sha.len().min(12)],
        summary.files_scanned,
        summary.chunks_total,
        summary.chunks_analyzed,
        summary.chunks_early_exited,
        summary.chunks_failed,
        candidate_failures_suffix
    )?;

    let incomplete = summary.chunks_failed > 0 || summary.candidates_failed > 0;
    if incomplete {
        write_colored(
            out,
            Color::Yellow,
            &format!(
                "\nWarning: scan incomplete ({} chunk(s) and {} candidate verification(s) failed).\n",
                summary.chunks_failed, summary.candidates_failed
            ),
        )?;
    }

    if summary.findings.is_empty() {
        if !incomplete {
            write_colored(out, Color::Green, clean_scan_message(summary.min_severity))?;
        }
    } else {
        writeln!(out, "\nVerified Findings ({}):", summary.findings.len())?;
        for (idx, bug) in summary.findings.iter().enumerate() {
            writeln!(out)?;
            write!(out, "{}. ", idx + 1)?;
            let badge_color = if bug.severity.eq_ignore_ascii_case("Critical") {
                Color::Red
            } else {
                Color::Yellow
            };
            write_colored(
                out,
                badge_color,
                &format!("[{}]", bug.severity.to_uppercase()),
            )?;
            writeln!(out, " {}", bug.canonical_title)?;
            if !bug.subsystems.is_empty() {
                writeln!(out, "   Subsystems: {}", bug.subsystems.join(", "))?;
            }
            if let Some(ref intro) = bug.introduced_in_commit {
                writeln!(out, "   Introduced: {}", intro)?;
            }
            if let Some(ref bugid) = bug.submitted_bugid {
                writeln!(out, "   Bug ID:     {} (newly discovered)", bugid)?;
            } else if let Some(ref dup_bugid) = bug.duplicate_of_bugid {
                writeln!(out, "   Bug ID:     {} (duplicate)", dup_bugid)?;
            }
            if let Some(locs) = bug.locations.as_array() {
                for loc in locs {
                    if let Some(formatted) = format_location(loc) {
                        writeln!(out, "   Location:   {}", formatted)?;
                    }
                }
            }
            writeln!(out)?;
            for line in bug.canonical_description.lines() {
                writeln!(out, "   {}", line)?;
            }
            if !bug.severity_explanation.trim().is_empty() {
                writeln!(out)?;
                writeln!(out, "   Severity Rationale:")?;
                for line in bug.severity_explanation.lines() {
                    writeln!(out, "   {}", line)?;
                }
            }
        }
    }

    if summary.tokens_in > 0 || summary.tokens_out > 0 || summary.tokens_cached > 0 {
        writeln!(
            out,
            "\nTokens: {} in / {} out / {} cached",
            summary.tokens_in, summary.tokens_out, summary.tokens_cached
        )?;
    }
    Ok(())
}

fn current_git_toplevel() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    Settings::checkout_toplevel_in(&cwd).map_err(|e| {
        format!(
            "could not resolve the Git worktree for {}: {e}",
            cwd.display()
        )
        .into()
    })
}

fn print_review_result(
    result: &Value,
    input: &str,
    color_choice: ColorChoice,
    report_preexisting: bool,
) -> std::io::Result<()> {
    let mut stdout = StandardStream::stdout(color_choice);
    write_review_result(&mut stdout, result, input, report_preexisting)
}

/// The related pre-existing mode `sashiko review` runs in. Only the Linux
/// workflow has the selection and disclosure-check stages, so asking for it
/// on another project is an error rather than a review that silently
/// reports nothing.
fn related_preexisting_mode(
    project: ReviewProfile,
    requested: bool,
    min_severity: sashiko::db::SeverityFloor,
) -> Result<RelatedPreexistingMode, String> {
    if !requested {
        return Ok(RelatedPreexistingMode::Disabled);
    }
    if project != ProjectId::Linux.into() {
        return Err(format!(
            "--report-related-preexisting is only supported for --project linux, not {}",
            project.as_str()
        ));
    }
    Ok(RelatedPreexistingMode::Enabled { min_severity })
}

/// Prints the related pre-existing bugs of `--report-related-preexisting`,
/// each with the note the review wrote for the author. Like other
/// pre-existing bugs they do not affect the exit code.
fn write_related_preexisting(out: &mut impl WriteColor, review: &Value) -> std::io::Result<()> {
    let Some(items) = review
        .get("related_preexisting")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    else {
        return Ok(());
    };
    writeln!(out, "\nRelated Pre-existing Findings:")?;
    for item in items {
        let severity = item
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let problem = sashiko::related_preexisting::problem_of(item).trim();
        writeln!(out, "- [{severity}] {problem}")?;
        if let Some(note) = item.get("report_text").and_then(Value::as_str) {
            let rendered =
                sashiko::related_preexisting::render_report_text_with_footnote(note, None);
            for line in rendered.trim().lines() {
                writeln!(out, "    {line}")?;
            }
        }
    }
    Ok(())
}

/// Prints the experimental series-level design assessment when `[review] design`
/// or `--design` was enabled. Like pre-existing findings, design concerns are
/// advisory and do not set a non-zero exit code.
fn write_design_assessment(out: &mut impl WriteColor, review: &Value) -> std::io::Result<()> {
    let Some(da) = review.get("design_assessment") else {
        return Ok(());
    };
    let verdict = da
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let verdict_color = match verdict {
        "sound" => Color::Green,
        "much_better_alternative" => Color::Red,
        "concerns" => Color::Yellow,
        _ => Color::Cyan,
    };

    write!(out, "\nDesign Assessment (experimental): ")?;
    write_colored(out, verdict_color, verdict)?;
    writeln!(out)?;

    if let Some(problem) = da
        .get("problem_statement")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        write_indented_field(out, "Problem", problem)?;
    }

    let concerns = da
        .get("concerns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if concerns.is_empty() {
        if let Some(reason) = da
            .get("verdict_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            write_indented_field(out, "Note", reason)?;
        }
        return Ok(());
    }

    for item in concerns {
        let sig = item
            .get("significance")
            .and_then(Value::as_str)
            .unwrap_or("important")
            .to_ascii_uppercase();
        let cat = item
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("other");
        let summary = item
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let patch_prefix = item
            .get("patch_index")
            .and_then(Value::as_u64)
            .map(|idx| format!("Patch {idx}: "))
            .unwrap_or_default();

        writeln!(out, "- [{sig} | {cat}] {patch_prefix}{summary}")?;
        if let Some(req) = item
            .get("request")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            write_indented_field(out, "Request", req)?;
        }
        if let Some(anchors) = item.get("anchors").and_then(Value::as_array) {
            for anchor in anchors.iter().take(2) {
                let kind = anchor.get("kind").and_then(Value::as_str).unwrap_or("");
                let reference = anchor.get("ref").and_then(Value::as_str).unwrap_or("");
                let quote = anchor
                    .get("quote")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !reference.is_empty() && !quote.is_empty() {
                    writeln!(out, "    Anchor ({kind} {reference}): {quote}")?;
                }
            }
        }
    }
    Ok(())
}

fn write_review_result(
    out: &mut impl WriteColor,
    result: &Value,
    _input: &str,
    report_preexisting: bool,
) -> std::io::Result<()> {
    if let Some(error) = result.get("error").and_then(|v| v.as_str())
        && !error.is_empty()
    {
        writeln!(out)?;
        write_colored(out, Color::Red, "Error: ")?;
        writeln!(out, "{}", error)?;
    }
    for lost in result_failed_stages(result) {
        let field = |key: &str| lost.get(key).and_then(Value::as_str).unwrap_or("?");
        write_colored(out, Color::Red, "\nIncomplete: ")?;
        writeln!(
            out,
            "patch {} lost stage '{}': {}",
            lost.get("patch_index").and_then(Value::as_i64).unwrap_or(0),
            field("stage"),
            field("error")
        )?;
    }

    let Some(review) = result.get("review") else {
        return Ok(());
    };
    let Some(findings) = review.get("findings").and_then(|v| v.as_array()) else {
        write_colored(out, Color::Green, "\nNo AI review was run.\n")?;
        return Ok(());
    };
    let (preexisting_findings, patch_findings): (Vec<&Value>, Vec<&Value>) =
        findings.iter().partition(|f| is_preexisting_finding(f));

    let counts = count_findings_slice(&patch_findings);
    let has_related = review
        .get("related_preexisting")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    let has_preexisting = (report_preexisting && !preexisting_findings.is_empty()) || has_related;
    let has_design_concerns = review
        .get("design_assessment")
        .and_then(|da| da.get("concerns"))
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());

    let unverified = review["unverified"]
        .as_array()
        .filter(|items| !items.is_empty());
    if patch_findings.is_empty() && !result_is_incomplete(result) {
        let msg = if unverified.is_some() {
            "\nNo verified patch findings.\n"
        } else if has_preexisting {
            no_patch_findings_message(true)
        } else if has_design_concerns {
            "\nNo bug findings.\n"
        } else {
            no_patch_findings_message(false)
        };
        write_colored(out, Color::Green, msg)?;
    } else if !patch_findings.is_empty() {
        writeln!(out, "\nFindings:")?;
        write_finding_counts(out, &counts)?;
        write_grouped_findings(out, &patch_findings, false)?;
    }

    if report_preexisting && !preexisting_findings.is_empty() {
        let preexisting_counts = count_findings_slice(&preexisting_findings);
        writeln!(out, "\nPre-existing Findings:")?;
        write_finding_counts(out, &preexisting_counts)?;
        write_grouped_findings(out, &preexisting_findings, true)?;
    }

    write_related_preexisting(out, review)?;
    if let Some(items) = unverified {
        for item in items {
            writeln!(
                out,
                "\nUnverified (patch {}{}): {}\nEvidence needed: {}",
                item["patch_index"],
                if item["preexisting"] == true {
                    ", pre-existing"
                } else {
                    ""
                },
                item["description"].as_str().unwrap_or_default(),
                item["evidence_needed"].as_str().unwrap_or_default()
            )?;
        }
    }
    write_design_assessment(out, review)?;

    if let Some(inline) = result.get("inline_review").and_then(|v| v.as_str())
        && !inline.trim().is_empty()
        && inline.trim() != "No issues found."
    {
        writeln!(out, "\nInline Review:")?;
        for line in inline.lines() {
            if line.starts_with("diff ") || line.starts_with("+++") || line.starts_with("---") {
                writeln!(out, "{}", line)?;
            } else if line.starts_with('+') {
                write_colored(out, Color::Green, line)?;
                writeln!(out)?;
            } else if line.starts_with('-') {
                write_colored(out, Color::Red, line)?;
                writeln!(out)?;
            } else if line.starts_with("@@") {
                write_colored(out, Color::Cyan, line)?;
                writeln!(out)?;
            } else {
                writeln!(out, "{}", line)?;
            }
        }
    }

    let tokens_in = result
        .get("tokens_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let tokens_out = result
        .get("tokens_out")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let tokens_cached = result
        .get("tokens_cached")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if tokens_in > 0 || tokens_out > 0 || tokens_cached > 0 {
        writeln!(
            out,
            "\nTokens: {} in / {} out / {} cached",
            tokens_in, tokens_out, tokens_cached
        )?;
    }

    Ok(())
}

fn write_finding_counts(out: &mut impl WriteColor, counts: &FindingCounts) -> std::io::Result<()> {
    write!(out, "  Critical: ")?;
    write_colored(out, Color::Red, &counts.critical.to_string())?;
    write!(out, "  High: ")?;
    write_colored(out, Color::Red, &counts.high.to_string())?;
    write!(out, "  Medium: ")?;
    write_colored(out, Color::Yellow, &counts.medium.to_string())?;
    write!(out, "  Low: ")?;
    write_colored(out, Color::Cyan, &counts.low.to_string())?;
    if counts.unknown != 0 {
        write!(out, "  Unknown: {}", counts.unknown)?;
    }
    writeln!(out, "\n")
}

fn write_grouped_findings(
    out: &mut impl WriteColor,
    findings: &[&Value],
    include_details: bool,
) -> std::io::Result<()> {
    let mut grouped_findings: std::collections::BTreeMap<i64, Vec<&Value>> =
        std::collections::BTreeMap::new();
    let mut ungrouped_findings = Vec::new();

    for &finding in findings {
        if let Some(p_idx) = finding.get("patch_index").and_then(|v| v.as_i64()) {
            grouped_findings.entry(p_idx).or_default().push(finding);
        } else {
            ungrouped_findings.push(finding);
        }
    }

    for (p_idx, patch_findings) in grouped_findings {
        let subject = patch_findings
            .first()
            .and_then(|f| f.get("patch_subject"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        write!(out, "  --- Patch [{}] ", p_idx)?;
        if !subject.is_empty() {
            write_colored(out, Color::Cyan, subject)?;
        }
        writeln!(out, " ---")?;
        for finding in patch_findings {
            write_finding(out, finding, include_details)?;
        }
        writeln!(out)?;
    }

    if !ungrouped_findings.is_empty() {
        writeln!(out, "  --- General Findings ---")?;
        for finding in ungrouped_findings {
            write_finding(out, finding, include_details)?;
        }
    }

    Ok(())
}

fn severity_color(severity: &str) -> Color {
    match severity.to_ascii_lowercase().as_str() {
        "critical" | "high" => Color::Red,
        "medium" => Color::Yellow,
        "low" => Color::Cyan,
        _ => Color::White,
    }
}

fn write_finding(
    out: &mut impl WriteColor,
    finding: &Value,
    include_details: bool,
) -> std::io::Result<()> {
    let severity = finding
        .get("severity")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let color = severity_color(severity);
    let problem = finding
        .get("problem")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    write!(out, "  ")?;
    write_colored(out, color, &format!("[{}] ", severity))?;
    writeln!(out, "{}", problem)?;

    if include_details {
        write_locations(out, finding)?;
        if let Some(rationale) = finding
            .get("severity_explanation")
            .or_else(|| finding.get("reasoning"))
            .and_then(|v| v.as_str())
        {
            write_indented_field(out, "Rationale", rationale)?;
        }
    }

    Ok(())
}

fn format_location(loc: &Value) -> Option<String> {
    let file = loc
        .get("file")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let line = loc.get("line").and_then(|v| v.as_i64()).filter(|&l| l > 0);
    let symbol = loc
        .get("function_or_symbol")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let formatted = match (line, symbol) {
        (Some(l), Some(s)) => format!("{file}:{l} ({s})"),
        (Some(l), None) => format!("{file}:{l}"),
        (None, Some(s)) => format!("{file} ({s})"),
        (None, None) => file.to_string(),
    };
    Some(formatted)
}

fn write_locations(out: &mut impl WriteColor, item: &Value) -> std::io::Result<()> {
    if let Some(locations) = item.get("locations").and_then(|v| v.as_array()) {
        let mut wrote_any = false;
        for loc in locations {
            if let Some(formatted) = format_location(loc) {
                writeln!(out, "    Location: {}", formatted)?;
                wrote_any = true;
            }
        }
        if wrote_any {
            return Ok(());
        }
    }

    if let Some(formatted) = format_location(item) {
        writeln!(out, "    Location: {}", formatted)?;
    }
    Ok(())
}

fn write_indented_field(
    out: &mut impl WriteColor,
    label: &str,
    value: &str,
) -> std::io::Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let mut lines = trimmed.lines();
    if let Some(first) = lines.next() {
        writeln!(out, "    {}: {}", label, first)?;
        for line in lines {
            writeln!(out, "      {}", line)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct FindingCounts {
    critical: usize,
    high: usize,
    medium: usize,
    low: usize,
    unknown: usize,
}

fn no_patch_findings_message(report_preexisting: bool) -> &'static str {
    if report_preexisting {
        "\nNo patch-introduced issues found.\n"
    } else {
        "\nNo issues found.\n"
    }
}

fn is_preexisting_finding(finding: &Value) -> bool {
    finding
        .get("preexisting")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn count_findings_slice(findings: &[&Value]) -> FindingCounts {
    let mut counts = FindingCounts::default();
    for finding in findings {
        match finding
            .get("severity")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "critical" => counts.critical += 1,
            "high" => counts.high += 1,
            "medium" => counts.medium += 1,
            "low" => counts.low += 1,
            _ => counts.unknown += 1,
        }
    }
    counts
}

fn write_colored(out: &mut impl WriteColor, color: Color, text: &str) -> std::io::Result<()> {
    out.set_color(ColorSpec::new().set_fg(Some(color)))?;
    write!(out, "{}", text)?;
    out.reset()
}

#[cfg(feature = "server")]
fn write_bold(out: &mut impl WriteColor, text: &str) -> std::io::Result<()> {
    out.set_color(ColorSpec::new().set_bold(true))?;
    write!(out, "{}", text)?;
    out.reset()
}

fn eprint_colored(color_choice: ColorChoice, color: Color, text: &str) -> std::io::Result<()> {
    let mut stderr = StandardStream::stderr(color_choice);
    stderr.set_color(ColorSpec::new().set_fg(Some(color)))?;
    write!(&mut stderr, "{}", text)?;
    stderr.reset()
}

#[cfg(feature = "server")]
#[derive(Debug, PartialEq, Eq)]
enum ProcessStatus {
    Ingested,
    Error,
}

#[cfg(feature = "server")]
async fn fail_fetching_patchset_logged(worker_db: &Database, root_msg_id: &str, err_msg: &str) {
    if let Err(e) = worker_db.fail_fetching_patchset(root_msg_id, err_msg).await {
        error!(
            "Failed to mark fetching patchset {} as Failed: {}",
            root_msg_id, e
        );
    }
}

#[cfg(feature = "server")]
#[allow(clippy::too_many_arguments)]
async fn process_parsed_article(
    worker_db: &Database,
    article: ParsedArticle,
    git_patch_id: Option<String>,
    policy: &sashiko::email_policy::EmailPolicyConfig,
    subsystem_mapping: &[sashiko::settings::SubsystemMapping],
    review_settings: &sashiko::settings::ReviewSettings,
    acl: &sashiko::settings::AclSettings,
) -> ProcessStatus {
    let ParsedArticle {
        group,
        article_id,
        source,
        metadata,
        patch,
        baseline,
        failed_error,
        skip_filters,
        only_filters,
        mr_url,
        mr_title,
        mr_number,
        submitter_email,
        // The caller settles the receipt, because only it knows whether the
        // whole batch made it through.
        receipt: _,
    } = article;

    let mut root_msg_id = resolve_root_msg_id(source, &article_id);

    // Handle ingestion failure
    if let Some(err) = failed_error {
        debug!("Handling ingestion failure for {}: {}", article_id, err);
        if let Err(e) = worker_db.update_patchset_error(&root_msg_id, &err).await {
            error!("Failed to update patchset error in DB: {}", e);
        }
        return ProcessStatus::Ingested; // Successfully handled the failure event
    }

    let mut metadata = match metadata {
        Some(m) => m,
        None => {
            let err_msg = format!(
                "Missing metadata for article {} (group: {})",
                article_id, group
            );
            error!("{}", err_msg);
            fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
            return ProcessStatus::Error;
        }
    };

    let mut patch_opt = patch;

    let author_email = sashiko::patch::extract_email(&metadata.author);

    if sashiko::email_router::EmailRouter::is_ignored_author(policy, &author_email) {
        if metadata.is_patch_or_cover {
            debug!(
                "Ignoring patch/cover from {} according to email policy",
                author_email
            );
        }
        metadata.is_patch_or_cover = false;
        patch_opt = None;
    }

    if matches!(source, MessageSource::Nntp | MessageSource::GitArchive)
        && (metadata.is_patch_or_cover || patch_opt.is_some())
        && let Some(ingest_filter) = policy.ingest_filter_for_nntp_group(&group)
    {
        let subject_prefixes = sashiko::patch::get_subject_prefixes(&metadata.subject);
        let touched_paths = match patch_opt.as_ref() {
            Some(p) => sashiko::baseline::extract_files_from_diff(&p.diff),
            None if metadata.index == 0 => {
                sashiko::patch::extract_files_from_diffstat(&metadata.body)
            }
            None => Vec::new(),
        };
        if !ingest_filter.allows_submission(&subject_prefixes, &touched_paths) {
            tracing::debug!(
                "Skipping non-matching NNTP patch/cover {} in {} (subject: {:?})",
                metadata.message_id,
                group,
                metadata.subject
            );
            metadata.is_patch_or_cover = false;
            patch_opt = None;
        }
    }

    // Resolve baseline ID if provided.  A baseline that does not name an
    // object is dropped here rather than stored, so review never has to
    // decide what an unresolvable one means.
    let baseline_id = match baseline.as_deref().map(CommitId::parse) {
        Some(Some(commit)) => match worker_db
            .create_baseline(None, None, Some(commit.as_str()))
            .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                error!("Failed to create baseline for {}: {}", commit, e);
                None
            }
        },
        Some(None) => {
            warn!(
                "Ignoring submitted baseline of {}: not a commit ID",
                article_id
            );
            None
        }
        None => None,
    };

    // 1. Thread Resolution
    let (thread_id, is_git_import, git_import_total) = if let Some(rest) =
        group.strip_prefix("git-import:")
    {
        // format is "count:range"
        let parts: Vec<&str> = rest.splitn(2, ':').collect();
        let (total_count, range) = if parts.len() == 2 {
            (parts[0].parse::<u32>().unwrap_or(0), parts[1])
        } else {
            (0, rest)
        };

        let safe_range = range.replace(['/', ':', ' ', '.'], "_");
        root_msg_id = format!("git-import-{}@sashiko.local", safe_range);
        match worker_db
            .ensure_thread_for_message(&root_msg_id, metadata.date)
            .await
        {
            Ok(tid) => (tid, true, total_count),
            Err(e) => {
                let err_msg = format!("Failed to ensure thread for git import {}: {}", range, e);
                error!("{}", err_msg);
                fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
                return ProcessStatus::Error;
            }
        }
    } else if group == "git-fetch" || group == "api-submit" {
        // Group these by article_id (which is the range or single SHA/local_id)
        // For singletons, the message itself is the root.
        match worker_db
            .ensure_thread_for_message(&root_msg_id, metadata.date)
            .await
        {
            Ok(tid) => (tid, false, 0),
            Err(e) => {
                let err_msg = format!("Failed to ensure thread for group {}: {}", group, e);
                error!("{}", err_msg);
                fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
                return ProcessStatus::Error;
            }
        }
    } else if let Some(ref reply_to) = metadata.in_reply_to {
        match worker_db
            .ensure_thread_for_message(reply_to, metadata.date)
            .await
        {
            Ok(tid) => (tid, false, 0),
            Err(e) => {
                let err_msg = format!("Failed to ensure thread for parent {}: {}", reply_to, e);
                error!("{}", err_msg);
                fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
                if reply_to != &root_msg_id {
                    fail_fetching_patchset_logged(worker_db, reply_to, &err_msg).await;
                }
                return ProcessStatus::Error;
            }
        }
    } else {
        match worker_db
            .ensure_thread_for_message(&metadata.message_id, metadata.date)
            .await
        {
            Ok(tid) => (tid, false, 0),
            Err(e) => {
                let err_msg = format!(
                    "Failed to ensure thread for self {}: {}",
                    metadata.message_id, e
                );
                error!("{}", err_msg);
                fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
                return ProcessStatus::Error;
            }
        }
    };

    let is_git_hash = article_id.len() == 40 && article_id.chars().all(|c| c.is_ascii_hexdigit());
    // Only optimize storage (skip body) if it's a bulk git import where we have the archives
    let (body_to_store, git_hash_opt) = if is_git_hash && group.starts_with("git-import") {
        ("", Some(article_id.as_str()))
    } else {
        (metadata.body.as_str(), None)
    };

    let refs_hdr = if metadata.references.is_empty() {
        None
    } else {
        let cleaned_refs: Vec<String> = metadata
            .references
            .iter()
            .map(|r| r.trim_matches(|c| c == '<' || c == '>').to_string())
            .collect();
        Some(cleaned_refs.join(" "))
    };

    // 2. Create Message
    if let Err(e) = worker_db
        .create_message_with_references(
            &metadata.message_id,
            thread_id,
            metadata.in_reply_to.as_deref(),
            &metadata.author,
            &metadata.subject,
            metadata.date,
            body_to_store,
            &metadata.to,
            &metadata.cc,
            git_hash_opt,
            Some(&group),
            refs_hdr.as_deref(),
        )
        .await
    {
        let err_msg = format!("Failed to create message: {}", e);
        error!("{}", err_msg);
        fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
        if let Some(ref reply_to) = metadata.in_reply_to
            && reply_to != &root_msg_id
        {
            fail_fetching_patchset_logged(worker_db, reply_to, &err_msg).await;
        }
        return ProcessStatus::Error;
    }

    // Subsystem Identification and Linking
    let mut subsystems = identify_subsystems(&metadata.to, &metadata.cc, subsystem_mapping);

    if let Some(p) = patch_opt.as_ref() {
        let files = sashiko::baseline::extract_files_from_diff(&p.diff);
        let path_subsystems = identify_subsystems_from_paths(&files, subsystem_mapping);
        subsystems.extend(path_subsystems);
    }

    // The MAINTAINERS sections this part touches, which is a different
    // question from the mailing list labels above and answered from different
    // evidence. Those come from Cc: and name lists that anyone can address;
    // these come from the files the patch actually changes and name the people
    // the kernel trusts with that code. Only these decide who may later read
    // the series' review transcripts, so they are kept apart all the way down
    // to their own table rather than merged into the labels here.
    let maintainer_sections: Vec<sashiko::db::AttributedSubsystem> = patch_opt
        .as_ref()
        .map(|p| sashiko::maintainers::sections_for_diff(&p.diff))
        .unwrap_or_default();

    if group.starts_with("git-import") || group == "git-fetch" {
        let (label, email) = if let Some(url) = &mr_url {
            if let Some(repo_name) = sashiko::forge::extract_repo_name_from_mr_url(url) {
                let email = format!("git-import-{}", repo_name);
                (repo_name, email)
            } else {
                ("from git".to_string(), "git-import".to_string())
            }
        } else {
            ("from git".to_string(), "git-import".to_string())
        };
        subsystems.push((label, email));
    }
    subsystems.sort();
    subsystems.dedup();

    let mut subsystem_ids = Vec::new();
    for (name, email) in &subsystems {
        match worker_db.ensure_subsystem(name, email).await {
            Ok(sid) => subsystem_ids.push(sid),
            Err(e) => error!("Failed to ensure subsystem {}: {}", name, e),
        }
    }

    if let Ok(Some(msg_id_db)) = worker_db
        .get_message_id_by_msg_id(&metadata.message_id)
        .await
    {
        // Link to Mailing List
        match worker_db.get_mailing_list_id_by_name(&group).await {
            Ok(Some(list_id)) => {
                if let Err(e) = worker_db
                    .add_message_to_mailing_list(msg_id_db, list_id)
                    .await
                {
                    error!(
                        "Failed to link message {} to list {}: {}",
                        metadata.message_id, group, e
                    );
                } else {
                    // info!("Linked message {} to list {}", metadata.message_id, group);
                }
            }
            Ok(None) => {
                if group != "git-fetch" && group != "manual" {
                    warn!("Mailing list not found for group: {}", group);
                }
            }
            Err(e) => {
                error!("Failed to resolve mailing list for group {}: {}", group, e);
            }
        }

        // Link Subsystems
        for &sid in &subsystem_ids {
            if let Err(e) = worker_db.add_subsystem_to_message(msg_id_db, sid).await {
                error!("Failed to link message to subsystem: {}", e);
            }
            if let Err(e) = worker_db.add_subsystem_to_thread(thread_id, sid).await {
                error!("Failed to link thread to subsystem: {}", e);
            }
        }

        // Link Recipients
        process_recipients(worker_db, msg_id_db, &metadata.to, "To").await;
        process_recipients(worker_db, msg_id_db, &metadata.cc, "Cc").await;
    }

    // Removed baseline detection from ingestion as it's now part of review process

    // Removed per-article info log
    /*
    let subject = if metadata.subject.len() > 80 {
        format!("{}...", &metadata.subject[..77])
    } else {
        metadata.subject.clone()
    };
    debug!(
        "Article: group={}, id={}, author={}, subject=\"{}\"",
        group, article_id, metadata.author, subject
    );
    */

    if !metadata.is_patch_or_cover
        && let Some(ref patch) = patch_opt
        && metadata.index == 1
        && metadata.total == 1
        && sashiko::patch::is_promotable_reply_patch_subject(&metadata.subject)
    {
        match worker_db
            .find_in_thread_followup_version(
                thread_id,
                &metadata.message_id,
                &metadata.author,
                &metadata.subject,
                git_patch_id.as_deref(),
                &patch.diff,
            )
            .await
        {
            Ok(Some(next_version)) => {
                metadata.is_patch_or_cover = true;
                metadata.version = Some(next_version);
                metadata.subject =
                    sashiko::patch::promote_reply_patch_subject(&metadata.subject, next_version);
            }
            Ok(None) => {}
            Err(e) => {
                let err_msg = format!(
                    "Failed to check in-thread follow-up version for {}: {}",
                    metadata.message_id, e
                );
                error!("{}", err_msg);
                fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
                if root_msg_id != metadata.message_id {
                    fail_fetching_patchset_logged(worker_db, &metadata.message_id, &err_msg).await;
                }
                if let Some(ref reply_to) = metadata.in_reply_to
                    && reply_to != &root_msg_id
                {
                    fail_fetching_patchset_logged(worker_db, reply_to, &err_msg).await;
                }
                return ProcessStatus::Error;
            }
        }
    }

    let cover_letter_id: Option<String> = if group == "git-fetch" {
        // Always use root_msg_id for git-fetch to match the placeholder ID
        Some(root_msg_id.clone())
    } else if group == "api-submit" || group.starts_with("git-import") {
        if metadata.total == 1 {
            Some(metadata.message_id.clone())
        } else {
            Some(root_msg_id.clone())
        }
    } else if metadata.index == 0 || metadata.total == 1 {
        Some(metadata.message_id.clone())
    } else {
        // git send-email points a part at its cover letter, but a series is
        // just as often posted in reply to an unrelated thread or to its own
        // previous version. Naming this series after that message would hand
        // it somebody else's identity, so a part that cannot find its own
        // cover letter names the series after itself; the database keeps the
        // lowest-numbered part's name.
        let parent_is_our_cover_letter = match metadata.in_reply_to.as_deref() {
            Some(parent) => worker_db
                .message_is_cover_letter_for(
                    parent,
                    &metadata.author,
                    metadata.total,
                    metadata.version,
                )
                .await
                .unwrap_or(false),
            None => false,
        };

        if parent_is_our_cover_letter {
            metadata.in_reply_to.clone()
        } else {
            Some(metadata.message_id.clone())
        }
    };

    if metadata.is_patch_or_cover {
        let (subject, author, total_parts, strict_author, effective_version) = if is_git_import {
            let range = group
                .strip_prefix("git-import:")
                .and_then(|s| s.split_once(':').map(|(_, r)| r))
                .unwrap_or("unknown");
            (
                format!("Git Import: {}", range),
                "Sashiko Git Import".to_string(),
                if git_import_total > 0 {
                    git_import_total
                } else {
                    metadata.total
                },
                false,
                metadata.version,
            )
        } else if group == "git-fetch"
            && let (Some(title), Some(number)) = (&mr_title, &mr_number)
        {
            let mr_ver = worker_db
                .get_mr_version_for_commit_range_in_repo(*number, mr_url.as_deref(), &root_msg_id)
                .await
                .unwrap_or(1);
            (
                sashiko::forge::format_mr_subject(mr_url.as_deref(), *number, mr_ver, title),
                metadata.author.clone(),
                metadata.total,
                is_strict_author(source, metadata.total),
                Some(mr_ver),
            )
        } else {
            (
                metadata.subject.clone(),
                metadata.author.clone(),
                metadata.total,
                is_strict_author(source, metadata.total),
                metadata.version,
            )
        };

        let max_embargo_hours = calculate_embargo_hours(&subject, &subsystems, policy);
        let pacing_eligible = is_respin_pacing_eligible(source, mr_url.as_deref(), mr_number);
        let now_ts = chrono::Utc::now().timestamp();
        let base_time = metadata.received_date.unwrap_or(now_ts);

        let embargo_until = if max_embargo_hours > 0 {
            Some(base_time.saturating_add(i64::from(max_embargo_hours).saturating_mul(3600)))
        } else {
            None
        };

        // Defer completion for all eligible NNTP patchsets so effective
        // pacing_hours can be resolved from the stored subject and unioned
        // subsystems before promoting the series.
        let deferred_db = pacing_eligible.then(|| worker_db.with_deferred_completion(true));
        let ingest_db = deferred_db.as_ref().unwrap_or(worker_db);

        match ingest_db
            .create_patchset_with_default_priority_and_submitter(
                thread_id,
                cover_letter_id.as_deref(),
                metadata.message_id.as_str(),
                &subject,
                &author,
                // Use server-side timestamp (received_date) when available,
                // falling back to the email's Date: header. This prevents
                // stale mbox timestamps from skewing queue ordering.
                metadata.received_date.unwrap_or(metadata.date),
                total_parts,
                PARSER_VERSION,
                &metadata.to,
                &metadata.cc,
                effective_version,
                metadata.index,
                baseline_id,
                strict_author,
                skip_filters.as_ref(),
                only_filters.as_ref(),
                review_settings.default_priority,
                submitter_email.as_deref(),
            )
            .await
        {
            Ok(Some(patchset_id)) => {
                let change_id_ok =
                    if let Some(cid) = sashiko::patch::parse_b4_change_id(&metadata.body) {
                        if let Err(e) = worker_db
                            .set_patchset_change_id_if_unset(patchset_id, &cid)
                            .await
                        {
                            warn!("Failed to set change_id on patchset {}: {}", patchset_id, e);
                            false
                        } else {
                            true
                        }
                    } else {
                        true
                    };
                if mr_url.is_some() || mr_title.is_some() || mr_number.is_some() {
                    let slug = if let (Some(url), Some(num)) = (&mr_url, mr_number) {
                        sashiko::forge::extract_repo_name_from_mr_url(url)
                            .map(|repo| format!("{}-{}", repo, num))
                    } else {
                        None
                    };
                    if let Err(e) = worker_db
                        .update_patchset_mr_metadata(
                            patchset_id,
                            mr_url.as_deref(),
                            mr_title.as_deref(),
                            mr_number,
                            slug.as_deref(),
                        )
                        .await
                    {
                        error!(
                            "Failed to update MR metadata for patchset {}: {}",
                            patchset_id, e
                        );
                    }
                }

                for &sid in &subsystem_ids {
                    if let Err(e) = worker_db.add_subsystem_to_patchset(patchset_id, sid).await {
                        error!("Failed to link patchset to subsystem: {}", e);
                    }
                }

                let (effective_pacing_hours, routing_ok) = if pacing_eligible {
                    match worker_db.get_patchset_routing_metadata(patchset_id).await {
                        Ok(Some(routing)) => {
                            let (_, pac) = resolve_patchset_delay_policy(
                                &routing.subject,
                                routing.subsystems,
                                &routing.to_recipients,
                                &routing.cc_recipients,
                                subsystem_mapping,
                                &subsystems,
                                policy,
                            );
                            (pac, true)
                        }
                        Ok(None) => (0, true),
                        Err(e) => {
                            warn!(
                                "Failed to load routing metadata for patchset {}: {}",
                                patchset_id, e
                            );
                            (0, false)
                        }
                    }
                } else {
                    (0, true)
                };

                #[allow(clippy::collapsible_if)]
                if let Some(until) = embargo_until {
                    if let Err(e) = worker_db
                        .set_patchset_embargo_until_if_non_terminal(patchset_id, until)
                        .await
                    {
                        error!(
                            "Failed to set embargo_until for patchset {}: {}",
                            patchset_id, e
                        );
                    }
                }

                // Evaluate respin pacing before create_patch_with_git_patch_id
                // so any series already linked via cover letter, change-id,
                // body link, or subject/author carries embargo_until before
                // status flips to Pending. Reset pre_patch_prev_id to None on
                // transient error so the post-patch pass retries it.
                let (pre_patch_prev_id, pre_patch_pacing_ok) = if effective_pacing_hours > 0 {
                    let prev_id = match worker_db.get_previous_patchset_id_fresh(patchset_id).await
                    {
                        Ok(prev) => prev,
                        Err(e) => {
                            warn!(
                                "Failed to read previous_patchset_id for patchset {}: {}",
                                patchset_id, e
                            );
                            None
                        }
                    };
                    let maintainers = sashiko::maintainers::get_global_maintainers();
                    match worker_db
                        .apply_respin_pacing_at(
                            patchset_id,
                            effective_pacing_hours,
                            base_time,
                            now_ts,
                            Some(metadata.message_id.as_str()),
                            acl,
                            maintainers.as_deref(),
                        )
                        .await
                    {
                        Ok(_) => (prev_id, true),
                        Err(e) => {
                            warn!(
                                "Failed to apply respin pacing to patchset {}: {}",
                                patchset_id, e
                            );
                            (None, false)
                        }
                    }
                } else {
                    (None, true)
                };

                let priority = review_settings.calculate_priority(&subject);
                if let Err(e) = worker_db
                    .update_patchset_priority_on_ingest(
                        patchset_id,
                        priority,
                        review_settings.default_priority,
                    )
                    .await
                {
                    warn!("Failed to set priority on patchset {}: {}", patchset_id, e);
                }

                if review_settings.batch_window_secs > 0 && !review_settings.batch_tiers.is_empty()
                {
                    let (series_author, series_date) =
                        match worker_db.get_patchset_author_and_date(patchset_id).await {
                            Ok(Some((a, d))) => (a, d),
                            _ => (
                                author.clone(),
                                metadata.received_date.unwrap_or(metadata.date),
                            ),
                        };
                    let window_duration = review_settings.batch_window_secs as i64;
                    let window_start = series_date.saturating_sub(window_duration);
                    let window_end = series_date.saturating_add(window_duration);
                    match worker_db
                        .count_recent_patchsets_by_author(&series_author, window_start, window_end)
                        .await
                    {
                        Ok(count) => {
                            let mut matched_priority: Option<i64> = None;
                            for tier in &review_settings.batch_tiers {
                                if count >= tier.min_size {
                                    matched_priority = Some(match matched_priority {
                                        Some(p) => p.min(tier.priority),
                                        None => tier.priority,
                                    });
                                }
                            }
                            if let Some(batch_prio) = matched_priority
                                && let Err(e) = worker_db
                                    .deprioritize_author_batch(
                                        &series_author,
                                        window_start,
                                        window_end,
                                        batch_prio,
                                    )
                                    .await
                            {
                                warn!(
                                    "Failed to deprioritize author batch for {}: {}",
                                    series_author, e
                                );
                            }
                        }
                        Err(e) => {
                            warn!(
                                "Failed to count recent patchsets for {}: {}",
                                series_author, e
                            );
                        }
                    }
                }

                // Added rather than replaced: a series arrives one part at a
                // time, and the attribution is the union of what every part
                // touches. A failure here is logged and not fatal, because it
                // can only leave the series attributed to fewer sections than
                // it should be, which withholds transcripts rather than
                // disclosing them. Dropping the whole part instead would lose
                // the patch itself over a permissions detail.
                if let Err(e) = worker_db
                    .add_patchset_maintainer_sections(patchset_id, &maintainer_sections)
                    .await
                {
                    error!(
                        "Failed to attribute patchset {} to MAINTAINERS sections: {}",
                        patchset_id, e
                    );
                }
                if let Ok(true) = worker_db.record_patchset_ingested_rollup(patchset_id).await {
                    sashiko::metrics::inc_patchsets_ingested(1);
                }

                // Do not write the patch row or increment received_parts when
                // persisting a b4 change-id failed for a paced (or unresolved)
                // NNTP patchset, so NNTP retries without losing the change-id.
                if pacing_eligible && !change_id_ok && (effective_pacing_hours > 0 || !routing_ok) {
                    return ProcessStatus::Error;
                }

                if let Some(patch) = patch_opt {
                    match ingest_db
                        .create_patch_with_git_patch_id(
                            patchset_id,
                            &patch.message_id,
                            patch.part_index,
                            &patch.diff,
                            git_patch_id.as_deref(),
                        )
                        .await
                    {
                        Ok(patch_id) => {
                            // Re-check pacing while completion is still
                            // deferred whenever post-commit lineage
                            // reconciliation newly linked this series (e.g.
                            // patch 1 carrying a version link arrived last) or
                            // the pre-patch pacing call failed.
                            let post_pacing_ok = if effective_pacing_hours > 0 {
                                match worker_db.get_previous_patchset_id_fresh(patchset_id).await {
                                    Ok(post_prev)
                                        if post_prev.is_some()
                                            && post_prev != pre_patch_prev_id =>
                                    {
                                        let maintainers =
                                            sashiko::maintainers::get_global_maintainers();
                                        let post_now = chrono::Utc::now().timestamp();
                                        match worker_db
                                            .apply_respin_pacing_at(
                                                patchset_id,
                                                effective_pacing_hours,
                                                base_time,
                                                post_now,
                                                Some(metadata.message_id.as_str()),
                                                acl,
                                                maintainers.as_deref(),
                                            )
                                            .await
                                        {
                                            Ok(_) => true,
                                            Err(e) => {
                                                warn!(
                                                    "Failed to apply post-patch respin pacing to patchset {}: {}",
                                                    patchset_id, e
                                                );
                                                false
                                            }
                                        }
                                    }
                                    Ok(_) => true,
                                    Err(e) => {
                                        warn!(
                                            "Failed to re-read previous_patchset_id for patchset {}: {}",
                                            patchset_id, e
                                        );
                                        false
                                    }
                                }
                            } else {
                                true
                            };
                            for &sid in &subsystem_ids {
                                if let Err(e) =
                                    worker_db.add_subsystem_to_patch(patch_id, sid).await
                                {
                                    error!("Failed to link patch to subsystem: {}", e);
                                }
                            }
                            if let Ok(true) = worker_db.record_patch_ingested_rollup(patch_id).await
                            {
                                sashiko::metrics::inc_patches_ingested(1);
                            }
                            if pacing_eligible {
                                if !routing_ok || !post_pacing_ok {
                                    return ProcessStatus::Error;
                                }
                                if let Err(e) =
                                    worker_db.finalize_patchset_completion(patchset_id).await
                                {
                                    error!(
                                        "Failed to finalize completion for patchset {}: {}",
                                        patchset_id, e
                                    );
                                    return ProcessStatus::Error;
                                }
                            }
                        }
                        Err(e) => {
                            let err_msg = format!("Failed to save patch: {}", e);
                            error!("{}", err_msg);
                            let target_id = cover_letter_id.as_deref().unwrap_or(&root_msg_id);
                            fail_fetching_patchset_logged(worker_db, target_id, &err_msg).await;
                            if target_id != root_msg_id {
                                fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg)
                                    .await;
                            }
                            return ProcessStatus::Error;
                        }
                    }
                } else if pacing_eligible {
                    if !routing_ok || !pre_patch_pacing_ok {
                        return ProcessStatus::Error;
                    }
                    if let Err(e) = worker_db.finalize_patchset_completion(patchset_id).await {
                        error!(
                            "Failed to finalize completion for patchset {}: {}",
                            patchset_id, e
                        );
                        return ProcessStatus::Error;
                    }
                }
                ProcessStatus::Ingested
            }
            Ok(None) => {
                // Skipped patchset creation (reply mismatch or duplicate)
                // BUT message was ingested successfully.
                ProcessStatus::Ingested
            }
            Err(e) => {
                let err_msg = format!("Failed to save patchset: {}", e);
                error!("{}", err_msg);
                let target_id = cover_letter_id.as_deref().unwrap_or(&root_msg_id);
                fail_fetching_patchset_logged(worker_db, target_id, &err_msg).await;
                if target_id != root_msg_id {
                    fail_fetching_patchset_logged(worker_db, &root_msg_id, &err_msg).await;
                }
                ProcessStatus::Error
            }
        }
    } else {
        // Skipped patchset creation/update for non-patch message
        // BUT message was ingested successfully.
        ProcessStatus::Ingested
    }
}

#[cfg(feature = "server")]
async fn process_recipients(
    db: &Database,
    message_id: i64,
    recipients: &str,
    recipient_type: &str,
) {
    for raw in sashiko::patch::split_address_list(recipients) {
        let raw = raw.as_str();

        let (name, email) = if let Some(start) = raw.find('<') {
            if let Some(end) = raw.find('>') {
                if end > start {
                    let name = raw[..start].trim();
                    let email = &raw[start + 1..end];
                    (
                        if name.is_empty() { None } else { Some(name) },
                        email.trim(),
                    )
                } else {
                    (None, raw)
                }
            } else {
                (None, raw)
            }
        } else {
            (None, raw)
        };

        if email.is_empty() {
            continue;
        }

        match db.ensure_person(name, email).await {
            Ok(person_id) => {
                if let Err(e) = db
                    .add_message_recipient(message_id, person_id, recipient_type)
                    .await
                {
                    // Ignore duplicates
                    if !e.to_string().contains("UNIQUE constraint failed") {
                        error!(
                            "Failed to add recipient {} to message {}: {}",
                            email, message_id, e
                        );
                    }
                }
            }
            Err(e) => {
                error!("Failed to ensure person {}: {}", email, e);
            }
        }
    }
}

#[cfg(feature = "server")]
fn extract_subject_prefixes(subject: &str) -> Vec<String> {
    let mut prefixes = Vec::new();
    let mut in_bracket = false;
    let mut current_block = String::new();

    for c in subject.chars() {
        if c == '[' {
            in_bracket = true;
            current_block.clear();
        } else if c == ']' {
            if in_bracket {
                let parts = current_block.split_whitespace();
                for part in parts {
                    let part_lower = part.to_lowercase();
                    if part_lower == "patch" || part_lower == "rfc" {
                        continue;
                    }
                    if part_lower.starts_with('v')
                        && part_lower[1..].chars().all(|c| c.is_ascii_digit())
                    {
                        continue;
                    }
                    if part_lower.contains('/')
                        && part_lower.chars().all(|c| c.is_ascii_digit() || c == '/')
                    {
                        continue;
                    }
                    if !part_lower.is_empty() {
                        prefixes.push(part_lower.to_string());
                    }
                }
            }
            in_bracket = false;
        } else if in_bracket {
            current_block.push(c);
        }
    }
    prefixes
}

// Helper function to map To/Cc to Subsystems
#[cfg(feature = "server")]
fn resolve_list_delay_hours(
    subject: &str,
    subsystems: &[(String, String)],
    policy: &sashiko::email_policy::EmailPolicyConfig,
    default_hours: u32,
    select: impl Fn(&sashiko::email_policy::MailingListPolicy) -> Option<u32>,
) -> u32 {
    let subject_prefixes = extract_subject_prefixes(subject);
    let mut matched_subsystem_policies = Vec::new();

    for (_, email) in subsystems {
        let Some(email_mailbox) = sashiko::patch::extract_canonical_mailbox(email) else {
            continue;
        };
        let email_bare = email_mailbox.to_ascii_lowercase();
        for (list_key, sp) in &policy.lists {
            let list_bare = sashiko::patch::extract_canonical_mailbox(list_key)
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| sashiko::email_policy::extract_bare_email(list_key));
            if email_bare == list_bare {
                matched_subsystem_policies.push(sp);
            }
        }
    }

    let mut explicit_delays = Vec::new();
    let mut prefix_matched_delays = Vec::new();

    for sp in &matched_subsystem_policies {
        if let Some(delay) = select(sp) {
            explicit_delays.push(delay);

            if !sp.subject_prefixes.is_empty()
                && subject_prefixes.iter().any(|prefix| {
                    sp.subject_prefixes
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(prefix))
                })
            {
                prefix_matched_delays.push(delay);
            }
        }
    }

    let delays_to_consider = if !prefix_matched_delays.is_empty() {
        prefix_matched_delays
    } else {
        explicit_delays
    };

    delays_to_consider
        .into_iter()
        .min()
        .unwrap_or(default_hours)
}

#[cfg(feature = "server")]
fn calculate_embargo_hours(
    subject: &str,
    subsystems: &[(String, String)],
    policy: &sashiko::email_policy::EmailPolicyConfig,
) -> u32 {
    resolve_list_delay_hours(
        subject,
        subsystems,
        policy,
        policy.defaults.embargo_hours,
        |sp| sp.embargo_hours,
    )
}

#[cfg(feature = "server")]
fn calculate_respin_pacing_hours(
    subject: &str,
    subsystems: &[(String, String)],
    policy: &sashiko::email_policy::EmailPolicyConfig,
) -> u32 {
    resolve_list_delay_hours(
        subject,
        subsystems,
        policy,
        policy.defaults.respin_pacing_hours,
        |sp| sp.respin_pacing_hours,
    )
}

/// Respin pacing applies only to NNTP mailing-list submissions, leaving forge
/// pull requests (including on dual-mode repositories), local git imports, and
/// explicit API submissions unaffected.
#[cfg(feature = "server")]
fn is_respin_pacing_eligible(
    source: MessageSource,
    mr_url: Option<&str>,
    mr_number: Option<i64>,
) -> bool {
    source == MessageSource::Nntp && mr_url.is_none() && mr_number.is_none()
}

#[cfg(feature = "server")]
fn resolve_patchset_delay_policy(
    subject: &str,
    mut stored_subsystems: Vec<(String, String)>,
    to_recipients: &str,
    cc_recipients: &str,
    subsystem_mapping: &[sashiko::settings::SubsystemMapping],
    extra_subsystems: &[(String, String)],
    policy: &sashiko::email_policy::EmailPolicyConfig,
) -> (u32, u32) {
    stored_subsystems.extend(identify_subsystems(
        to_recipients,
        cc_recipients,
        subsystem_mapping,
    ));
    stored_subsystems.extend(extra_subsystems.iter().cloned());
    stored_subsystems.sort();
    stored_subsystems.dedup();
    (
        calculate_embargo_hours(subject, &stored_subsystems, policy),
        calculate_respin_pacing_hours(subject, &stored_subsystems, policy),
    )
}

#[cfg(feature = "server")]
async fn recover_interrupted_patchsets(
    worker_db: &Database,
    policy: &sashiko::email_policy::EmailPolicyConfig,
    subsystem_mapping: &[sashiko::settings::SubsystemMapping],
    acl: &sashiko::settings::AclSettings,
    maintainers: Option<&sashiko::maintainers::MaintainersIndex>,
) {
    let mut skip_ids = Vec::new();
    match worker_db.get_stranded_complete_nntp_patchsets().await {
        Ok(candidates) => {
            let now_ts = chrono::Utc::now().timestamp();
            for ps in candidates {
                let (embargo_hours, pacing_hours) = resolve_patchset_delay_policy(
                    &ps.subject,
                    ps.subsystems,
                    &ps.to_recipients,
                    &ps.cc_recipients,
                    subsystem_mapping,
                    &[],
                    policy,
                );
                if embargo_hours > 0 {
                    let embargo_until = ps
                        .date
                        .saturating_add(i64::from(embargo_hours).saturating_mul(3600));
                    if let Err(e) = worker_db
                        .set_patchset_embargo_until_if_non_terminal(ps.id, embargo_until)
                        .await
                    {
                        warn!(
                            "Failed to apply startup static embargo to stranded patchset {}: {}",
                            ps.id, e
                        );
                        skip_ids.push(ps.id);
                        continue;
                    }
                }
                if let Err(e) = worker_db.reconcile_version_lineage(ps.id).await {
                    warn!(
                        "Failed to reconcile lineage for stranded patchset {}: {}",
                        ps.id, e
                    );
                    if pacing_hours > 0 {
                        skip_ids.push(ps.id);
                        continue;
                    }
                }
                if pacing_hours > 0
                    && let Err(e) = worker_db
                        .apply_respin_pacing_at(
                            ps.id,
                            pacing_hours,
                            ps.date,
                            now_ts,
                            None,
                            acl,
                            maintainers,
                        )
                        .await
                {
                    warn!(
                        "Failed to apply startup respin pacing to stranded patchset {}: {}",
                        ps.id, e
                    );
                    skip_ids.push(ps.id);
                    continue;
                }
                if let Err(e) = worker_db.finalize_patchset_completion(ps.id).await {
                    warn!("Failed to promote stranded patchset {}: {}", ps.id, e);
                    skip_ids.push(ps.id);
                }
            }
        }
        Err(e) => {
            error!(
                "Failed to query stranded complete patchsets for startup pacing recovery: {}",
                e
            );
            return;
        }
    }

    match worker_db
        .fail_interrupted_fetching_patchsets_excluding_promotion(&skip_ids)
        .await
    {
        Ok(count) if count > 0 => {
            info!("Marked {} interrupted Fetching patchsets as Failed", count);
        }
        Ok(_) => {}
        Err(e) => error!("Failed to clean up interrupted Fetching patchsets: {}", e),
    }
}

#[cfg(feature = "server")]
fn resolve_root_msg_id(source: MessageSource, article_id: &str) -> String {
    match source {
        MessageSource::Nntp
        | MessageSource::ApiFetchThread
        | MessageSource::GitArchive
        | MessageSource::ApiInject => article_id.to_string(),
        MessageSource::GitFetch | MessageSource::GitImport => {
            format!("{}@sashiko.local", article_id)
        }
    }
}

/// A raw mbox accepted over the API, before it is split into articles.
#[cfg(feature = "server")]
struct RawMboxSubmission {
    raw: String,
    submission_id: String,
    source: MessageSource,
    group: String,
    baseline: Option<String>,
    skip_subjects: Option<Vec<String>>,
    only_subjects: Option<Vec<String>>,
    submitted_at: Option<i64>,
    submitter_email: Option<String>,
}

#[cfg(feature = "server")]
impl RawMboxSubmission {
    /// Splits and parses the mbox into articles that all carry the submission
    /// ID, which is what lets the grouping logic tie the messages together.
    /// Returns None when the mbox exceeds the message limit.
    fn into_articles(self) -> Option<Vec<ParsedArticle>> {
        let messages = sashiko::ingestor::split_mbox(self.raw.as_bytes());
        let count = messages.len();
        if count > 100 {
            error!(
                "Too many messages in mbox submission: {} (limit 100)",
                count
            );
            return None;
        }
        info!("Processing {} messages from raw mbox submission", count);

        let mut articles = Vec::with_capacity(count);
        for msg_raw in messages {
            match sashiko::patch::parse_email(&msg_raw) {
                Ok((mut metadata, patch)) => {
                    if self.submitted_at.is_some() {
                        metadata.received_date = self.submitted_at;
                    }
                    articles.push(ParsedArticle {
                        // The group stays "api-submit" so grouping logic triggers.
                        group: self.group.clone(),
                        article_id: self.submission_id.clone(),
                        source: self.source,
                        metadata: Some(metadata),
                        patch,
                        baseline: self.baseline.clone(),
                        failed_error: None,
                        skip_filters: self.skip_subjects.clone(),
                        only_filters: self.only_subjects.clone(),
                        mr_url: None,
                        mr_title: None,
                        mr_number: None,
                        submitter_email: self.submitter_email.clone(),
                        receipt: None,
                    });
                }
                Err(e) => {
                    debug!(
                        "Parse error for {}: {}",
                        sashiko::ingestor::extract_message_id(&msg_raw),
                        e
                    );
                }
            }
        }
        Some(articles)
    }
}

#[cfg(feature = "server")]
fn is_strict_author(source: MessageSource, total_parts: u32) -> bool {
    match source {
        MessageSource::GitImport => false,
        MessageSource::GitFetch if total_parts > 1 => false,
        MessageSource::ApiInject if total_parts > 1 => false,
        MessageSource::ApiFetchThread if total_parts > 1 => false,
        _ => true,
    }
}

#[cfg(feature = "server")]
fn identify_subsystems(
    to: &str,
    cc: &str,
    mapping: &[sashiko::settings::SubsystemMapping],
) -> Vec<(String, String)> {
    let mut subsystems = Vec::new();

    let compiled_rules: Vec<_> = mapping
        .iter()
        .filter_map(|rule| {
            regex::Regex::new(&rule.pattern)
                .ok()
                .map(|re| (re, &rule.name))
        })
        .collect();

    for email in sashiko::patch::split_address_list(to)
        .into_iter()
        .chain(sashiko::patch::split_address_list(cc))
    {
        let Some(mailbox) = sashiko::patch::extract_canonical_mailbox(&email) else {
            continue;
        };
        let lower_email = mailbox.to_ascii_lowercase();
        let mut matched = false;

        for (re, name) in &compiled_rules {
            if re.is_match(&lower_email) {
                subsystems.push(((*name).clone(), lower_email.clone()));
                matched = true;
            }
        }

        // Fallback for known mailing lists if no mapping is provided
        if !matched {
            if lower_email == "linux-kernel@vger.kernel.org" {
                subsystems.push(("LKML".to_string(), lower_email));
            } else if lower_email == "netdev@vger.kernel.org" {
                subsystems.push(("netdev".to_string(), lower_email));
            } else if sashiko::email_router::is_known_mailing_list_bare(&lower_email)
                && let Some((name, _)) = lower_email.split_once('@')
            {
                subsystems.push((name.to_string(), lower_email));
            }
        }
    }

    subsystems.sort();
    subsystems.dedup();
    subsystems
}

#[cfg(feature = "server")]
fn identify_subsystems_from_paths(
    paths: &[String],
    mapping: &[sashiko::settings::SubsystemMapping],
) -> Vec<(String, String)> {
    let mut subsystems = Vec::new();
    let compiled_rules: Vec<_> = mapping
        .iter()
        .filter_map(|rule| {
            regex::Regex::new(&rule.pattern)
                .ok()
                .map(|re| (re, &rule.name))
        })
        .collect();

    for path in paths {
        let lower_path = path.to_lowercase();
        for (re, name) in &compiled_rules {
            if re.is_match(&lower_path) {
                subsystems.push(((*name).clone(), (*name).clone() + "@forge.local"));
            }
        }
    }

    subsystems.sort();
    subsystems.dedup();
    subsystems
}

#[cfg(feature = "server")]
fn should_start_nntp_ingestor(settings: &Settings) -> bool {
    settings.has_nntp_config() && !(settings.forge.enabled && settings.forge.disable_nntp)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "server")]
    mod api_injection;

    use super::*;

    #[test]
    fn codex_env_opt_in_requires_a_non_empty_value() {
        assert!(!codex_env_opt_in(None));
        assert!(!codex_env_opt_in(Some(String::new())));
        assert!(!codex_env_opt_in(Some("  ".to_string())));
        assert!(codex_env_opt_in(Some("[]".to_string())));
    }

    #[test]
    #[cfg(feature = "server")]
    fn daemon_strips_checkout_codex_routes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        assert!(
            sashiko::git_cmd::in_dir(&target)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let path = target.join("Settings.toml");
        std::fs::write(
            &path,
            r#"[ai]
provider = "codex-cli"
model = "primary"
[ai.codex_cli]
[[ai.codex_cli.fallbacks]]
model = "gpt-6-sol"
[[ai.codex_cli.model_overrides]]
model = "primary"
context_window = 500000
[review]
concurrency = 2
"#,
        )
        .unwrap();
        let mut settings = Settings::load(Some(&path)).unwrap();
        assert!(restrict_daemon_checkout_settings(
            &mut settings,
            &path,
            &target,
            false,
            false,
            false,
        ));
        let codex = settings.ai.codex_cli.as_ref().unwrap();
        assert!(codex.fallbacks.is_empty());
        assert!(codex.model_overrides.is_empty());
    }

    #[test]
    fn checkout_cannot_start_codex_without_an_operator_override() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("caller");
        let target = dir.path().join("target");
        for root in [&cwd, &target] {
            std::fs::create_dir(root).unwrap();
            assert!(
                sashiko::git_cmd::in_dir(root)
                    .args(["init", "-q"])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let outside = dir.path().join("user.toml");
        let review = Cli::parse_from(["sashiko", "review"]);
        let notes = Cli::parse_from([
            "sashiko", "notes", "build", "--unit", "a", "--out", "out", "--set", "test",
        ]);
        let scan = Cli::parse_from(["sashiko", "scan", "src", "--repo", target.to_str().unwrap()]);
        #[cfg(feature = "server")]
        let daemon = Cli::parse_from(["sashiko"]);
        for (cli, path, local) in [
            #[cfg(feature = "server")]
            (&daemon, target.join("Settings.toml"), true),
            #[cfg(feature = "server")]
            (&daemon, outside.clone(), false),
            (&review, cwd.join("Settings.toml"), true),
            (&notes, cwd.join("Settings.toml"), true),
            (&scan, target.join("Settings.toml"), true),
            (&scan, outside.clone(), false),
            (&review, outside, false),
        ] {
            for file_start in [None, Some(true), Some(false)] {
                let mut file = String::from(
                    "[ai]\nprovider = \"codex-cli\"\nmodel = \"test\"\n[review]\nconcurrency = 2\n",
                );
                if let Some(start) = file_start {
                    file.push_str(&format!(
                        "[ai.codex_cli]\nauto_start = {start}\neffort = \"high\"\n"
                    ));
                }
                for env_start in [None, Some(true), Some(false)] {
                    let mut input = config::Config::builder()
                        .add_source(config::File::from_str(&file, config::FileFormat::Toml));
                    if let Some(start) = env_start {
                        input = input
                            .set_override("ai.codex_cli.auto_start", start)
                            .unwrap();
                    }
                    let mut settings: Settings = input.build().unwrap().try_deserialize().unwrap();
                    match &cli.command {
                        Some(command)
                            if uses_checkout_codex_settings(command, &path, &settings, &cwd) =>
                        {
                            restrict_codex_start(&mut settings, env_start.is_some());
                        }
                        #[cfg(feature = "server")]
                        None => assert_eq!(
                            restrict_daemon_checkout_settings(
                                &mut settings,
                                &path,
                                &target,
                                env_start.is_some(),
                                false,
                                false,
                            ),
                            local
                        ),
                        _ => {}
                    }
                    let config = settings.ai.codex_cli.as_ref();
                    assert_eq!(
                        config.is_none_or(|c| c.auto_start),
                        env_start.unwrap_or(!local && file_start.unwrap_or(true)),
                        "{path:?}"
                    );
                    assert_eq!(
                        config.and_then(|c| c.effort.as_deref()),
                        file_start.map(|_| "high")
                    );
                }
            }
        }
    }

    #[test]
    fn preexisting_concerns_change_the_message_only_when_reported() {
        assert_eq!(no_patch_findings_message(false), "\nNo issues found.\n");
        assert_eq!(
            no_patch_findings_message(true),
            "\nNo patch-introduced issues found.\n"
        );
    }

    #[test]
    fn write_review_result_renders_verified_preexisting_findings_and_inline_report() {
        let result = serde_json::json!({
            "review": {
                "findings": [
                    {
                        "patch_index": 1,
                        "patch_subject": "hwmon: (nct6775) clean up probe",
                        "problem": "hwmon: nct6775: missing mutex unlock on error path in nct6775_probe()",
                        "severity": "High",
                        "severity_explanation": "data->update_lock is acquired before superio_select() and not released if it returns -ENODEV.",
                        "preexisting": true,
                        "locations": [
                            {
                                "file": "drivers/hwmon/nct6775-core.c",
                                "line": 412,
                                "function_or_symbol": "nct6775_probe"
                            }
                        ]
                    }
                ],
                "concerns": [
                    {
                        "type": "hwmon: nct6775: missing mutex unlock on error path in nct6775_probe()",
                        "description": "hwmon: nct6775: missing mutex unlock on error path in nct6775_probe()",
                        "reasoning": "data->update_lock is acquired before superio_select() and not released if it returns -ENODEV.",
                        "severity": "High",
                        "preexisting": true,
                        "locations": [
                            {
                                "file": "drivers/hwmon/nct6775-core.c",
                                "line": 412,
                                "function_or_symbol": "nct6775_probe"
                            }
                        ]
                    }
                ]
            },
            "inline_review": "Commit: abc123456789\nSubject: hwmon: (nct6775) clean up probe\n\n> \tmutex_lock(&data->update_lock);\n> \tret = superio_select(sio_data);\n> \tif (ret)\n> \t\treturn ret;\n\nThis problem wasn't introduced by this patch, but nct6775_probe() returns\nwithout unlocking data->update_lock when superio_select() fails.",
            "tokens_in": 1000,
            "tokens_out": 200,
            "tokens_cached": 500
        });

        let mut buf = Buffer::no_color();
        write_review_result(&mut buf, &result, "HEAD", true).unwrap();
        let output = String::from_utf8(buf.into_inner()).unwrap();

        assert!(output.contains("No patch-introduced issues found."));
        assert!(output.contains("Pre-existing Findings:"));
        assert!(output.contains("Critical: 0  High: 1  Medium: 0  Low: 0"));
        assert!(output.contains(
            "[High] hwmon: nct6775: missing mutex unlock on error path in nct6775_probe()"
        ));
        assert!(output.contains("Location: drivers/hwmon/nct6775-core.c:412 (nct6775_probe)"));
        assert!(output.contains(
            "Rationale: data->update_lock is acquired before superio_select() and not released if it returns -ENODEV."
        ));
        assert!(output.contains("Inline Review:"));
        assert!(output.contains("This problem wasn't introduced by this patch, but"));

        let mut default_buf = Buffer::no_color();
        write_review_result(&mut default_buf, &result, "HEAD", false).unwrap();
        let default_output = String::from_utf8(default_buf.into_inner()).unwrap();
        assert!(default_output.contains("\nNo issues found.\n"));
        assert!(!default_output.contains("Pre-existing Findings:"));
    }

    use termcolor::Buffer;

    #[test]
    fn unknown_impact_is_still_a_verified_finding() {
        let result = serde_json::json!({"review":{"findings":[{
            "severity": "Unknown", "problem": "A verified defect"
        }]}});
        let mut buf = Buffer::no_color();
        write_review_result(&mut buf, &result, "HEAD", false).unwrap();
        let output = String::from_utf8(buf.into_inner()).unwrap();
        assert!(output.contains("Unknown: 1"));
        assert!(output.contains("A verified defect"));
        assert!(!output.contains("No issues found."));
    }

    /// The terminfo entry for `term`, where this machine has one.
    ///
    /// Sashiko builds and tests in environments that may have no terminfo
    /// database at all, so we fall back to empty instead of failing.
    fn terminfo_for(term: &str) -> Option<terminfo::Database> {
        terminfo::Database::from_name(term).ok()
    }

    fn progress_state(display: OutputStream) -> ProgressState {
        ProgressState {
            project: ProjectId::Linux.into(),
            patches: std::collections::BTreeMap::new(),
            design: None,
            last_status: std::collections::BTreeMap::new(),
            last_design_status: None,
            total_turns: 0,
            terminal_width: display.size.1,
            terminal_rows: display.size.0,
            color_choice: display.color,
            reservation_capable: display.reservation_capable,
            reserved: 0,
            region_rows: 0,
            finished: false,
        }
    }

    fn patch_state(status: PatchStatus) -> PatchState {
        PatchState {
            index: 1,
            subject: "a patch".to_string(),
            status,
            planned_stages: Vec::new(),
            active_stages: std::collections::BTreeSet::new(),
            completed_stages: 0,
            active_stage_turns: std::collections::HashMap::new(),
            preliminary_stages: 0,
        }
    }

    /// A stream the display may keep lines of its own on, with no color: what a
    /// vt100 answers, and what keeps a painted frame out of the test output.
    fn reserving(size: (usize, usize)) -> OutputStream {
        OutputStream {
            color: ColorChoice::Never,
            reservation_capable: true,
            size,
        }
    }

    /// A stream the display is told about each change on.
    fn appending(size: (usize, usize)) -> OutputStream {
        OutputStream {
            color: ColorChoice::Never,
            reservation_capable: false,
            size,
        }
    }

    /// Sets a pty's window size, the way a terminal emulator does for the pty
    /// it owns.
    fn resize(pty: &std::fs::File, rows: u16, cols: u16) {
        rustix::termios::tcsetwinsize(
            pty,
            rustix::termios::Winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .expect("set the pty window size");
    }

    #[tokio::test]
    async fn emergency_display_cleanup_does_not_wait_for_session_files() {
        use std::time::Duration;

        let (release, blocked) = std::sync::mpsc::channel();
        let (started, removing) = tokio::sync::oneshot::channel();
        let (reset, restored) = tokio::sync::oneshot::channel();
        let cleanup = tokio::spawn(emergency_cleanup(
            move || {
                let _ = started.send(());
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            },
            move || {
                let _ = reset.send(());
            },
        ));
        // The blocking workers run on wall time. Cleanup must finish
        // while file removal is still blocked on the release channel.
        tokio::time::timeout(Duration::from_secs(2), async {
            removing.await.unwrap();
            restored.await.unwrap();
            cleanup.await.unwrap();
        })
        .await
        .unwrap();
        release.send(()).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stuck_provider_cleanup_does_not_prevent_later_cleanup() {
        let tasks = tokio_util::task::TaskTracker::new();
        let held = tasks.token();
        tasks.close();
        assert!(!finish_cleanup(tasks.wait()).await);
        drop(held);
        assert!(finish_cleanup(tasks.wait()).await);
    }

    #[tokio::test]
    async fn interrupted_publication_preserves_signal_exit_status() {
        const CHILD: &str = "SASHIKO_TEST_INTERRUPT_EXIT";
        if std::env::var_os(CHILD).is_some() {
            INTERRUPT.send_replace(Some(Interrupt {
                code: 130,
                display: None,
            }));
            publish_stdout(|| panic!("late stdout publication"))
                .await
                .unwrap();
            exit_dropping_sessions(3).await;
        }

        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::interrupted_publication_preserves_signal_exit_status",
            ])
            .env(CHILD, "1")
            .kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(130), "{output:?}");
    }

    #[tokio::test]
    async fn second_interrupt_exits_during_cleanup() {
        use rustix::process::{Signal, getpid, kill_process};
        const CHILD: &str = "SASHIKO_TEST_SECOND_INTERRUPT";
        if let Ok(second) = std::env::var(CHILD) {
            let mut pending = INTERRUPT.subscribe();
            let mut state = progress_state(reserving((24, 80)));
            state.reserved = 1;
            let display = Arc::new(std::sync::Mutex::new(state));
            exit_on_interrupt(Some(display.clone()));
            // A second registration must not escalate the first SIGINT.
            exit_on_interrupt(None);
            kill_process(getpid(), Signal::INT).unwrap();
            pending.changed().await.unwrap();
            assert_eq!(pending.borrow().as_ref().unwrap().code, 130);
            // Race main's first-signal cleanup in both orders.
            if second == "TERM" {
                pending.borrow().as_ref().unwrap().finish_display();
            } else if second == "LOCKED" {
                let (locked, wait) = tokio::sync::oneshot::channel();
                std::thread::spawn(move || {
                    let _guard = display.lock().unwrap();
                    locked.send(()).unwrap();
                    loop {
                        std::thread::park();
                    }
                });
                wait.await.unwrap();
                // On this single-thread runtime, a synchronous display
                // lock in the first exit path would block the second signal.
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    kill_process(getpid(), Signal::TERM).unwrap();
                });
                exit_dropping_sessions(130).await;
            }
            let signal = if second == "INT" {
                Signal::INT
            } else {
                Signal::TERM
            };
            kill_process(getpid(), signal).unwrap();
            std::future::pending::<()>().await;
        }

        // Exercise process exit only in a separate copy of this test.
        for (second, expected) in [("INT", 130), ("TERM", 143), ("LOCKED", 143)] {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", "tests::second_interrupt_exits_during_cleanup"])
                .env(CHILD, second)
                .kill_on_drop(true);
            let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.output())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(output.status.code(), Some(expected), "{output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            let resets = stderr.matches("\x1b[r").count();
            match second {
                "LOCKED" => assert_eq!(resets, 0, "{stderr:?}"),
                "TERM" => assert_eq!(resets, 1, "{stderr:?}"),
                // Only emergency cleanup runs here. It may time out.
                "INT" => assert!(resets <= 1, "{stderr:?}"),
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_stdout_publication_finishes_before_cleanup() {
        const CHILD: &str = "SASHIKO_TEST_STDOUT_PUBLICATION";
        if std::env::var_os(CHILD).is_some() {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let writer = tokio::spawn(publish_stdout(move || {
                let _ = started_tx.send(());
                release_rx.recv().unwrap();
                Ok(())
            }));
            started_rx.await.unwrap();
            INTERRUPT.send_replace(Some(Interrupt {
                code: 130,
                display: None,
            }));
            let mut draining = std::pin::pin!(drain_stdout_publication());
            std::future::poll_fn(|cx| {
                assert!(draining.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            release_tx.send(()).unwrap();
            draining.await;
            writer.await.unwrap().unwrap();
            // A signal cannot schedule another worker result after cleanup.
            publish_stdout(|| panic!("late stdout publication"))
                .await
                .unwrap();
            return;
        }

        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tests::interrupted_stdout_publication_finishes_before_cleanup",
            ])
            .env(CHILD, "1")
            .kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    #[tokio::test]
    async fn dropping_resize_watcher_stops_repaints() {
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        resize(&pty, 24, 80);
        let state = Arc::new(std::sync::Mutex::new(progress_state(reserving((24, 80)))));
        let (paint, mut repaints) = tokio::sync::mpsc::unbounded_channel();
        let watching = watch_for_resize(state, pty, move |_| {
            paint.send(()).unwrap();
        })
        .expect("follow a terminal that has a size");

        // Interrupting a pending review drops the watcher without joining it.
        // Its callback must be released even if no further SIGWINCH arrives.
        drop(watching);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), repaints.recv())
                .await
                .expect("resize task outlived the review"),
            None
        );
    }

    #[tokio::test]
    async fn test_a_resize_is_followed_while_the_review_runs() {
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        resize(&pty, 24, 80);

        let state = Arc::new(std::sync::Mutex::new(progress_state(reserving((24, 80)))));

        // Counted rather than painted: a frame painted here would be written to
        // the terminal running the test, and escape sequences left there outlive
        // the run.
        let painted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = painted.clone();
        let mut watching = watch_for_resize(
            state.clone(),
            pty.try_clone().expect("dup the pty"),
            move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .expect("follow a terminal that has a size");

        // What a terminal emulator does: change the window, then say so.
        resize(&pty, 24, 132);
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::WINCH)
            .expect("signal ourselves");

        // The signal is delivered to the task, so give it a chance to run.
        for _ in 0..200 {
            if state.lock().unwrap().terminal_width == 132 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            state.lock().unwrap().terminal_width,
            132,
            "the display kept drawing to the old width"
        );

        // And it is drawn again at that width, rather than waiting for whatever
        // the review does next.
        assert_eq!(painted.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A signal that leaves the width where it is redraws nothing. SIGWINCH
        // reaches the whole process, so a listener that repainted for every one
        // of them would repaint for windows that are not this stream.
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::WINCH)
            .expect("signal ourselves");
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(painted.load(std::sync::atomic::Ordering::SeqCst), 1);

        watching.shutdown().await;
    }

    #[tokio::test]
    async fn test_a_resize_between_starting_and_listening_is_not_missed() {
        // The display starts from the size it was given, and the window changes
        // before anything is listening for the signal that says so.
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        resize(&pty, 24, 80);
        let state = Arc::new(std::sync::Mutex::new(progress_state(reserving((24, 80)))));
        resize(&pty, 24, 132);

        // No signal is raised here: that one is gone. Registering asks for the
        // size itself, so the display is drawing to the window as it now is.
        let painted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = painted.clone();
        let watching = watch_for_resize(
            state.clone(),
            pty.try_clone().expect("dup the pty"),
            move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .expect("follow a terminal that has a size");

        assert_eq!(state.lock().unwrap().terminal_width, 132);
        assert_eq!(painted.load(std::sync::atomic::Ordering::SeqCst), 1);

        drop(watching);
    }

    #[tokio::test]
    async fn test_a_stream_with_no_window_is_not_followed() {
        // Nothing to follow: no size to ask for, and no terminal to resize.
        let redirected = std::fs::File::open("/dev/null").expect("open /dev/null");
        let state = Arc::new(std::sync::Mutex::new(progress_state(reserving((24, 80)))));

        assert!(watch_for_resize(state, redirected, render_progress).is_none());
    }

    #[test]
    fn test_window_size_asks_the_stream_it_is_given() {
        // Nothing to report from a stream that is no terminal.
        let redirected = std::fs::File::open("/dev/null").expect("open /dev/null");
        assert_eq!(window_size(&redirected), None);

        // Nor from a terminal whose size has never been set: a fresh pty master
        // answers isatty yes and zeroes for its window.
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        assert!(pty.is_terminal());
        assert_eq!(window_size(&pty), None);

        // Give that pty a size and the ioctl reads it back, rows first.
        rustix::termios::tcsetwinsize(
            &pty,
            rustix::termios::Winsize {
                ws_row: 42,
                ws_col: 118,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .expect("set the pty window size");
        assert_eq!(window_size(&pty), Some((42, 118)));
    }

    #[test]
    fn test_each_stream_is_asked_about_itself() {
        // std::io::IsTerminal cannot be implemented outside std, so these are
        // real descriptors: a pty master answers yes, /dev/null answers no.
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        let redirected = std::fs::File::open("/dev/null").expect("open /dev/null");
        let xterm = terminfo_for("xterm");

        // "auto" is the only mode that asks a stream anything, and it asks the
        // one it was handed: a redirected stdout must not silence stderr. Said of
        // a terminal that has color, where this machine can describe one.
        if let Some(xterm) = xterm.as_ref() {
            assert_eq!(
                OutputStream::detect(ColorMode::Auto, &pty, Some(xterm)).color,
                ColorChoice::Auto
            );
        }

        // A stream that is no terminal gets no color from a terminal that has
        // it: TERM describes the screen someone may be looking at, not the file
        // this stream was redirected to.
        assert_eq!(
            OutputStream::detect(ColorMode::Auto, &redirected, xterm.as_ref()).color,
            ColorChoice::Never
        );

        // "always" and "never" are answers about the run, so neither the stream
        // nor the terminal gets a say. This is what makes "--color always" work
        // under a Docker pipe, where the escapes reach the terminal but isatty
        // says no.
        for stream in [&pty, &redirected] {
            assert_eq!(
                OutputStream::detect(ColorMode::Always, stream, None).color,
                ColorChoice::Always
            );
            assert_eq!(
                OutputStream::detect(ColorMode::Never, stream, xterm.as_ref()).color,
                ColorChoice::Never
            );
        }
    }

    #[test]
    fn test_color_is_the_terminals_answer_and_not_isattys() {
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");

        // A terminal with no color to set. isatty cannot tell this apart from an
        // xterm, and terminfo can.
        assert!(pty.is_terminal());
        if let Some(vt100) = terminfo_for("vt100") {
            assert_eq!(
                OutputStream::detect(ColorMode::Auto, &pty, Some(&vt100)).color,
                ColorChoice::Never
            );
        }

        // Which terminals have color, straight from the database, for those of
        // them this machine has: a build environment carrying no terminfo at all
        // is a thing this has to work on, so it is a thing the test runs on.
        for (term, color) in [
            ("xterm", true),
            ("xterm-256color", true),
            ("linux", true),
            ("screen", true),
            ("ansi", true),
            ("vt100", false),
            ("xterm-mono", false),
            ("dumb", false),
        ] {
            if let Some(info) = terminfo_for(term) {
                assert_eq!(color_capable(&info), color, "{term}");
            }
        }
    }

    #[test]
    fn test_a_reserved_frame_addresses_its_own_lines() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));

        // Two lines wanted, so scrolling is confined to the 22 above them and
        // the frame is written at rows 23 and 24. Nothing is erased by walking
        // the cursor: each line is addressed and cleared where it stands.
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!(state.reserved, 2);
        assert!(
            painted.contains("\x1b[1;22r"),
            "no scroll region: {painted:?}"
        );
        assert!(painted.contains("\x1b[23;1H\x1b[2K"), "{painted:?}");
        assert!(painted.contains("\x1b[24;1H\x1b[2K"), "{painted:?}");
        assert!(
            !painted.contains("\x1b[F"),
            "walked the cursor: {painted:?}"
        );

        // The cursor ends on the last line of the region, which is where
        // ordinary output carries on from. Nothing is saved or restored.
        assert!(painted.ends_with("\x1b[22;1H"), "{painted:?}");
        assert!(!painted.contains("\x1b7"), "saved the cursor: {painted:?}");
        assert!(
            !painted.contains("\x1b8"),
            "restored the cursor: {painted:?}"
        );

        // Every frame asserts the region, not only the first: anything can hand
        // the margins back without saying so.
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert!(painted.contains("\x1b[1;22r"), "{painted:?}");
        assert!(painted.contains("\x1b[23;1H\x1b[2K"), "{painted:?}");

        // A patch more is a line more, so the region is set again.
        state.patches.insert(2, patch_state(PatchStatus::Reviewing));
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!(state.reserved, 3);
        assert!(painted.contains("\x1b[1;21r"), "{painted:?}");
    }

    #[test]
    fn test_room_is_scrolled_for_at_the_foot_of_the_screen() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));

        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");

        // Two lines scrolled for at row 24, the foot of the screen, where a
        // newline can only scroll. The region is handed back first, so those
        // newlines scroll all of the screen rather than the part above a region
        // already held, and the frame that follows is addressed outright.
        let addressed = painted.find("\x1b[23;1H").expect("a frame follows");
        assert_eq!(&painted[..addressed], "\x1b[r\x1b[24;1H\n\n\x1b[1;22r");

        // A patch more wants a line more, so one line more is scrolled for and
        // the region moves up with it.
        state.patches.insert(2, patch_state(PatchStatus::Reviewing));
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        let addressed = painted.find("\x1b[22;1H\x1b[2K").expect("a frame follows");
        assert_eq!(&painted[..addressed], "\x1b[r\x1b[24;1H\n\x1b[1;21r");
        assert!(painted.ends_with("\x1b[21;1H"), "{painted:?}");
    }

    #[test]
    fn test_the_last_frame_is_left_standing_when_the_review_ends() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));
        paint_progress(&mut state, &mut Buffer::no_color()).expect("paint a frame");
        assert_eq!((state.reserved, state.region_rows), (2, 24));

        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Kept)
            .expect("give the screen back");
        let written = String::from_utf8(end.into_inner()).expect("utf-8");

        // The margins go back, the cursor goes to the last line the display held,
        // and one newline scrolls the screen so the line after it is free. What
        // the review prints next — "Review complete", the report — lands there,
        // leaving the finished frame on screen above it.
        assert_eq!(written, "\x1b[r\x1b[24;1H\n");
        assert_eq!(state.reserved, 0);

        // Nothing erased and nothing restored: erasing would take the frame with
        // it, and a restore would put the cursor back among its rows, which is
        // how the report came to print over them.
        assert!(!written.contains("\x1b[2K"), "{written:?}");
        assert!(!written.contains("\x1b7"), "{written:?}");
        assert!(!written.contains("\x1b8"), "{written:?}");

        // Said again on the way out, as the review does: a display holding
        // nothing writes nothing. Handing back margins that are already back
        // homes the cursor, and the report would print from the top of the screen
        // over the log that is there.
        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Kept).expect("say nothing");
        assert!(end.into_inner().is_empty());
    }

    #[test]
    fn test_nothing_paints_once_the_display_has_finished() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));
        paint_progress(&mut state, &mut Buffer::no_color()).expect("paint a frame");

        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Kept)
            .expect("give the screen back");
        assert!(state.finished);

        // The report prints from here, and the resize watcher is still running for
        // a moment yet: a repaint in that moment would take a region back and draw
        // across it. So a frame asked for now writes nothing at all.
        let mut late = Buffer::no_color();
        paint_progress(&mut state, &mut late).expect("say nothing");
        assert!(late.into_inner().is_empty());
        assert_eq!(state.reserved, 0);
    }

    #[test]
    fn test_a_screen_that_has_shrunk_is_not_cleared_whole() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));
        paint_progress(&mut state, &mut Buffer::no_color()).expect("paint a frame");
        assert_eq!((state.reserved, state.region_rows), (2, 24));

        // The screen is now shorter than the display was holding. Clearing the
        // last two rows of it would clear rows that were never the display's, and
        // where it has shrunk below the count held, all of them. It knows where
        // those lines were only while the screen is the height they were placed
        // against, so here it clears nothing and hands the margins back.
        state.terminal_rows = 2;
        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Erased)
            .expect("give the screen back");
        let written = String::from_utf8(end.into_inner()).expect("utf-8");
        assert_eq!(written, "\x1b7\x1b[r\x1b8");
        assert_eq!(state.reserved, 0);
    }

    #[test]
    fn test_a_resize_moves_the_region_with_the_foot_of_the_screen() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));
        paint_progress(&mut state, &mut Buffer::no_color()).expect("paint a frame");
        assert_eq!((state.reserved, state.region_rows), (2, 24));

        // A shorter screen puts those lines somewhere else, and the cursor ends
        // on the last line of the region as it now is. The screen shrinking under
        // a display that put the cursor back where the log had left it is how the
        // cursor came to be stranded below the bottom margin, with every record
        // after it rewriting the same row and no resize able to help: the frame
        // that followed saved that row and restored it again.
        state.terminal_rows = 12;
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!((state.reserved, state.region_rows), (2, 12));
        assert!(painted.contains("\x1b[1;10r"), "{painted:?}");
        assert!(painted.contains("\x1b[11;1H\x1b[2K"), "{painted:?}");
        // Twelve rows less the two held, so the log carries on from inside the
        // margins rather than below them.
        assert!(painted.ends_with("\x1b[10;1H"), "{painted:?}");
    }

    #[test]
    fn test_the_screen_is_given_back_whole() {
        let mut state = progress_state(reserving((24, 100)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));
        paint_progress(&mut state, &mut Buffer::no_color()).expect("paint a frame");
        assert_eq!(state.reserved, 2);

        // A region left set is what outlives the process, so it is given back
        // whatever the display thinks it is holding.
        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Erased)
            .expect("give the screen back");
        let written = String::from_utf8(end.into_inner()).expect("utf-8");
        assert_eq!(state.reserved, 0);

        // Standing down mid-review: the two lines it held are cleared, scrolling
        // goes back to the whole screen, and the cursor is left where the output
        // had reached, since the lines it appends from here carry on from there.
        assert_eq!(
            written,
            "\x1b7\x1b[23;1H\x1b[2K\x1b[24;1H\x1b[2K\x1b[r\x1b8"
        );

        // Said again with nothing held, since a region left set outlives the
        // process and a resize can leave the count behind.
        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Erased).expect("say so again");
        assert_eq!(
            String::from_utf8(end.into_inner()).expect("utf-8"),
            "\x1b7\x1b[r\x1b8"
        );

        // A display that never took a region has none to give back.
        let mut state = progress_state(appending((24, 100)));
        let mut end = Buffer::no_color();
        release_progress_region(&mut state, &mut end, RegionExit::Erased).expect("nothing to do");
        assert!(end.into_inner().is_empty());
    }

    #[test]
    fn test_a_display_that_wants_most_of_the_screen_does_not_get_it() {
        // Three quarters is the most it may have, so eighteen lines of twenty
        // four: seventeen patches and the overall bar.
        assert!(worth_reserving(18, 24));
        assert!(!worth_reserving(19, 24));
        assert!(worth_reserving(3, 4));
        assert!(!worth_reserving(4, 4));

        let mut state = progress_state(reserving((24, 100)));
        for idx in 1..=17 {
            state.patches.insert(idx, patch_state(PatchStatus::Queued));
        }
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("paint a frame");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!(state.reserved, 18);
        assert!(painted.contains("\x1b[1;6r"), "{painted:?}");

        // One patch more and the display is not worth the screen. The region
        // goes back as it changes over, so what scrolled only inside it scrolls
        // everywhere again, and each change is appended from there on.
        state.patches.insert(18, patch_state(PatchStatus::Queued));
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append instead");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!(state.reserved, 0);

        // The lines it held are cleared and the region handed back, and what it
        // says from there on is text: nothing addresses a row again.
        let (given_back, appended) = painted
            .split_once("\x1b[r\x1b8")
            .expect("the region goes back");
        assert!(given_back.contains("\x1b[2K"), "{given_back:?}");
        assert!(
            !appended.contains('\x1b'),
            "still addressing lines: {appended:?}"
        );
        assert!(
            appended.contains("[Patch 18] a patch | Queued\n"),
            "{appended:?}"
        );

        // And once it has changed over, it says so once: the reset is not
        // repeated with every line it appends afterwards.
        state.patches.insert(19, patch_state(PatchStatus::Queued));
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append instead");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert!(!painted.contains("\x1b"), "said it again: {painted:?}");
        assert!(painted.contains("[Patch 19] a patch | Queued\n"));

        // A screen too small for any of it never takes a region to begin with.
        let mut state = progress_state(reserving((4, 100)));
        for idx in 1..=3 {
            state.patches.insert(idx, patch_state(PatchStatus::Queued));
        }
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append instead");
        assert_eq!(state.reserved, 0);
        assert!(
            String::from_utf8(frame.into_inner())
                .expect("utf-8")
                .contains("[Patch 1] a patch | Queued")
        );
    }

    #[test]
    fn test_a_terminal_with_no_scroll_region_gets_appended_lines() {
        let mut state = progress_state(appending((24, 80)));
        state.patches.insert(1, patch_state(PatchStatus::Queued));

        // Nothing is erased and no escape sequence is written, so the output
        // survives a terminal that can keep the display no lines of its own, and
        // a file with no terminal behind it at all.
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append a line");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!(painted, "      [Patch 1] a patch | Queued\n");
        assert_eq!(
            state.last_status.get(&1).map(String::as_str),
            Some("Queued")
        );

        // A status that has not changed is not said again: the appending display
        // speaks only when something does change.
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append nothing");
        assert!(frame.into_inner().is_empty());

        state.patches.insert(1, patch_state(PatchStatus::Finished));
        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append a line");
        let painted = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert_eq!(painted, "      [Patch 1] a patch | Finished\n");
    }

    #[test]
    fn test_how_the_display_draws_is_the_terminals_answer_too() {
        let pty = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        resize(&pty, 24, 80);
        let keeps_lines = |info: &terminfo::Database| {
            OutputStream::detect(ColorMode::Auto, &pty, Some(info)).reservation_capable
        };

        // Terminals that can keep the display lines of their own, for those of
        // them this machine has an entry for.
        for term in ["xterm", "linux", "screen", "vt100"] {
            if let Some(info) = terminfo_for(term) {
                assert!(keeps_lines(&info), "{term}");
            }
        }

        // TERM=ansi can be drawn over and has no scroll region, which is the
        // majority answer across the installed database: it is told about each
        // change instead, as a dumb terminal is.
        for term in ["ansi", "dumb"] {
            if let Some(info) = terminfo_for(term) {
                assert!(!keeps_lines(&info), "{term}");
                assert!(!reservation_capable(&info), "{term}");
            }
        }

        // As is a TERM terminfo does not know: a screen is not carved up on a
        // guess.
        assert!(!OutputStream::detect(ColorMode::Auto, &pty, None).reservation_capable);

        // A vt100 keeps its lines and still has no color: the two answers are
        // separate, and neither is read off the other.
        if let Some(vt100) = terminfo_for("vt100") {
            assert_eq!(
                OutputStream::detect(ColorMode::Auto, &pty, Some(&vt100)).color,
                ColorChoice::Never
            );
        }

        // Nor does a capable terminal keep lines where it reports no window: the
        // foot of the screen is not known, and lines placed against the 24x80
        // fallback would land in the middle of a taller one, over whatever was
        // there. A fresh pty master is exactly that terminal.
        let sizeless = std::fs::File::open("/dev/ptmx").expect("open /dev/ptmx");
        assert_eq!(window_size(&sizeless), None);
        if let Some(xterm) = terminfo_for("xterm") {
            let display = OutputStream::detect(ColorMode::Auto, &sizeless, Some(&xterm));
            assert!(!display.reservation_capable);
            assert_eq!(display.size, (24, 80));
            assert_eq!(display.color, ColorChoice::Auto);
        }
    }

    #[test]
    fn test_an_appended_line_does_not_turn_on_hidden_turn_counts() {
        // Two stages running, and the appending display has said so once.
        let mut state = progress_state(appending((24, 80)));
        let mut p = patch_state(PatchStatus::Reviewing);
        p.active_stages.insert("locking".to_string());
        p.active_stages.insert("security".to_string());
        p.active_stage_turns.insert("locking".to_string(), 2);
        state.patches.insert(1, p.clone());

        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append a line");
        let first = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert!(!first.is_empty(), "said nothing at all");

        // The other stage takes more turns than the first. Nothing the reader can
        // see has changed: the same two stages are running, and the counter that
        // moved is not in the line.
        p.active_stage_turns.insert("security".to_string(), 5);
        state.patches.insert(1, p);

        let mut frame = Buffer::no_color();
        paint_progress(&mut state, &mut frame).expect("append nothing");
        let second = String::from_utf8(frame.into_inner()).expect("utf-8");
        assert!(
            second.is_empty(),
            "said it again over a hidden turn count: {first:?} then {second:?}"
        );
    }

    #[test]
    fn test_status_label_drops_the_turn_counter_when_not_repainting() {
        let mut p = patch_state(PatchStatus::Reviewing);
        p.active_stages.insert("locking".to_string());
        p.active_stage_turns.insert("locking".to_string(), 3);

        assert_eq!(
            status_label(ProjectId::Linux.into(), &p, true),
            "Locking & Sync (turn 3)"
        );
        assert_eq!(
            status_label(ProjectId::Linux.into(), &p, false),
            "Locking & Sync"
        );

        // A repainting frame still leads with the busiest stage, since the counter
        // it shows says why that one leads. Security overtakes locking here.
        p.active_stages.insert("security".to_string());
        p.active_stage_turns.insert("security".to_string(), 9);
        assert_eq!(
            status_label(ProjectId::Linux.into(), &p, true),
            "Security Audit (turn 9) (+1 stages)"
        );

        // Without the counter the set's own order decides, so the line holds still
        // while the counters move underneath it.
        assert_eq!(
            status_label(ProjectId::Linux.into(), &p, false),
            "Locking & Sync (+1 stages)"
        );
        p.active_stage_turns.insert("locking".to_string(), 40);
        assert_eq!(
            status_label(ProjectId::Linux.into(), &p, false),
            "Locking & Sync (+1 stages)"
        );

        // It changes when the set changes, which is what the line is for.
        p.active_stages.remove("locking");
        assert_eq!(
            status_label(ProjectId::Linux.into(), &p, false),
            "Security Audit"
        );
    }

    #[test]
    fn test_the_stage_total_counts_only_the_preliminaries_that_ran() {
        let every = sashiko::workflows::default_stage_count(ProjectId::Linux);
        let planned = |names: &[&str], preliminary| PatchState {
            planned_stages: names.iter().map(|n| n.to_string()).collect(),
            preliminary_stages: preliminary,
            ..patch_state(PatchStatus::Reviewing)
        };
        let total = |p: &PatchState| patch_stage_total(ProjectId::Linux.into(), p);

        // A full review: the pre-screen and the planner both ran, and the fan-out
        // has not resolved yet, so assume the rest of them.
        assert_eq!(total(&planned(&[], 2)), 2 + every);

        // --stages locking: neither preliminary ran, and the plan is what was
        // asked for plus the consolidation stages that always follow.
        assert_eq!(total(&planned(&["locking"], 0)), 1);

        // A patch that left by an early exit ran fewer stages than it planned,
        // and the ones it skipped must leave the total rather than strand the bar
        // short of the work it did.
        let mut done = planned(&["locking"], 2);
        done.status = PatchStatus::Finished;
        done.completed_stages = 4;
        assert_eq!(total(&done), 4);

        done.status = PatchStatus::Failed;
        assert_eq!(total(&done), 4);
        assert_eq!(
            status_label(ProjectId::Linux.into(), &done, false),
            "Incomplete"
        );
    }

    #[test]
    fn test_progress_metrics_clamp_completed_stages_to_total() {
        assert_eq!(calculate_progress_metrics(1, 5, 20), (1, 100, 20));
        assert_eq!(calculate_progress_metrics(5, 2, 20), (2, 40, 8));
        assert_eq!(calculate_progress_metrics(0, 5, 20), (0, 0, 0));
    }

    #[test]
    fn test_project_defaults_to_linux_when_nothing_names_one() {
        // An existing deployment passes no flag and has no kind in its
        // settings, and must keep getting the kernel behaviour.
        assert_eq!(effective_project(None, None), Ok(ProjectId::Linux.into()));
    }

    #[test]
    fn test_project_flag_and_settings_are_each_enough_alone() {
        assert_eq!(
            effective_project(Some(ProjectId::Sashiko.into()), None),
            Ok(ProjectId::Sashiko.into())
        );
        assert_eq!(
            effective_project(None, Some(ProjectId::Sashiko)),
            Ok(ProjectId::Sashiko.into())
        );
    }

    #[test]
    fn test_project_flag_wins_when_the_settings_agree() {
        assert_eq!(
            effective_project(Some(ProjectId::Linux.into()), Some(ProjectId::Linux)),
            Ok(ProjectId::Linux.into())
        );
    }

    #[test]
    fn test_disagreeing_project_is_refused_rather_than_resolved() {
        // The settings file is what names the database, the git tree and the
        // port. Letting the flag win here would run one project against
        // another one's state, so neither side wins and the run stops.
        let err =
            effective_project(Some(ProjectId::Sashiko.into()), Some(ProjectId::Linux)).unwrap_err();
        assert!(err.contains("sashiko"), "{err}");
        assert!(err.contains("linux"), "{err}");
    }

    #[test]
    fn test_project_is_accepted_wherever_it_is_typed() {
        // Global, so it parses before a subcommand, after one, and with none.
        let bare = Cli::try_parse_from(["sashiko", "--project", "sashiko"]).unwrap();
        assert_eq!(bare.project, Some(ProjectId::Sashiko.into()));

        let before = Cli::try_parse_from(["sashiko", "--project", "sashiko", "review"]).unwrap();
        assert_eq!(before.project, Some(ProjectId::Sashiko.into()));

        let after = Cli::try_parse_from(["sashiko", "review", "--project", "sashiko"]).unwrap();
        assert_eq!(after.project, Some(ProjectId::Sashiko.into()));

        let absent = Cli::try_parse_from(["sashiko", "review"]).unwrap();
        assert_eq!(absent.project, None);
    }

    #[test]
    fn test_unknown_project_is_rejected_by_the_parser() {
        assert!(Cli::try_parse_from(["sashiko", "--project", "freebsd"]).is_err());
    }

    #[test]
    fn test_review_parses_related_preexisting_flags() {
        let parse = |args: &[&str]| {
            let mut all = vec!["sashiko", "review"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all)
        };
        let Some(Commands::Review {
            report_related_preexisting,
            related_preexisting_min_severity,
            ..
        }) = parse(&["--report-related-preexisting"]).unwrap().command
        else {
            panic!("expected the review subcommand");
        };
        assert!(report_related_preexisting);
        assert_eq!(
            related_preexisting_min_severity,
            sashiko::db::SeverityFloor::High
        );

        let Some(Commands::Review {
            related_preexisting_min_severity,
            ..
        }) = parse(&[
            "--report-related-preexisting",
            "--related-preexisting-min-severity",
            "medium",
        ])
        .unwrap()
        .command
        else {
            panic!("expected the review subcommand");
        };
        assert_eq!(
            related_preexisting_min_severity,
            sashiko::db::SeverityFloor::Medium
        );

        assert!(parse(&["--report-preexisting", "--report-related-preexisting"]).is_err());
        assert!(parse(&["--related-preexisting-min-severity", "low"]).is_err());
    }

    #[test]
    fn test_related_preexisting_mode_is_linux_only() {
        use sashiko::db::SeverityFloor;
        assert_eq!(
            related_preexisting_mode(ProjectId::Sashiko.into(), false, SeverityFloor::High),
            Ok(RelatedPreexistingMode::Disabled)
        );
        assert_eq!(
            related_preexisting_mode(ProjectId::Linux.into(), true, SeverityFloor::Medium),
            Ok(RelatedPreexistingMode::Enabled {
                min_severity: SeverityFloor::Medium
            })
        );
        let err = related_preexisting_mode(ProjectId::Qemu.into(), true, SeverityFloor::High)
            .unwrap_err();
        assert!(err.contains("only supported for --project linux"), "{err}");
    }

    #[test]
    fn gnome_settings_conflict_explains_how_to_select_the_local_profile() {
        let err =
            effective_project(Some(ReviewProfile::Gnome), Some(ProjectId::Linux)).unwrap_err();
        assert!(err.contains("omits project.kind"));
    }

    #[test]
    fn render_only_nonempty_unverified_observations() {
        let render = |items: Value| {
            let result = serde_json::json!({"review":{"findings":[], "unverified":items}});
            let mut out = termcolor::NoColor::new(Vec::new());
            write_review_result(&mut out, &result, "HEAD", false).unwrap();
            String::from_utf8(out.into_inner()).unwrap()
        };
        let text = render(
            serde_json::json!([{"patch_index":2,"description":"Focus moved", "evidence_needed":"Compare focus"}]),
        );
        assert!(text.contains("No verified patch findings."));
        assert!(text.contains("Unverified (patch 2): Focus moved\nEvidence needed: Compare focus"));
        let baseline = render(
            serde_json::json!([{"patch_index":2,"description":"Focus moved", "evidence_needed":"Compare focus", "preexisting":true}]),
        );
        assert!(baseline.contains("Unverified (patch 2, pre-existing): Focus moved"));
        assert!(!render(serde_json::json!([])).contains("No verified patch findings."));
    }

    #[test]
    fn test_write_review_result_renders_related_preexisting() {
        let result = serde_json::json!({
            "review": {
                "findings": [],
                "related_preexisting": [{
                    "description": "mm: lock held on the -EINVAL return",
                    "severity": "High",
                    "report_text": "> return -EINVAL;\n\nNot introduced by this patch, but ...",
                }],
            },
        });
        let mut out = termcolor::NoColor::new(Vec::new());
        write_review_result(&mut out, &result, "HEAD", false).unwrap();
        let text = String::from_utf8(out.into_inner()).unwrap();
        assert!(text.contains("Related Pre-existing Findings:"), "{text}");
        assert!(text.contains("No patch-introduced issues found."), "{text}");
        assert!(
            text.contains("- [High] mm: lock held on the -EINVAL return"),
            "{text}"
        );
        assert!(text.contains("    > return -EINVAL;"), "{text}");
    }

    #[test]
    fn test_write_review_result_names_a_lost_stage() {
        let result = serde_json::json!({
            "review": {
                "findings": [],
                "failed_stages": [{
                    "stage": "execution-flow",
                    "error": "LLM output was truncated by provider (e.g. hit max tokens)",
                    "patch_index": 1,
                }],
            },
        });
        let mut out = termcolor::NoColor::new(Vec::new());
        write_review_result(&mut out, &result, "HEAD", false).unwrap();
        let text = String::from_utf8(out.into_inner()).unwrap();
        assert!(
            text.contains(
                "Incomplete: patch 1 lost stage 'execution-flow': LLM output was truncated"
            ),
            "{text}"
        );
        assert!(!text.contains("No issues found"), "{text}");
        assert!(!text.contains("No patch-introduced issues found"), "{text}");
    }

    #[test]
    fn test_worker_parses_the_related_preexisting_floor() {
        let cli = Cli::try_parse_from([
            "sashiko",
            "worker",
            "--related-preexisting-min-severity",
            "High",
        ])
        .unwrap();
        let Some(Commands::Worker {
            related_preexisting_min_severity,
            ..
        }) = cli.command
        else {
            panic!("expected the worker subcommand");
        };
        assert_eq!(
            related_preexisting_min_severity,
            Some(sashiko::db::SeverityFloor::High)
        );

        assert!(
            Cli::try_parse_from([
                "sashiko",
                "worker",
                "--related-preexisting-min-severity",
                "unknown",
            ])
            .is_err()
        );
        // Reporting every pre-existing bug and only related ones are exclusive.
        assert!(
            Cli::try_parse_from([
                "sashiko",
                "worker",
                "--report-preexisting",
                "--related-preexisting-min-severity",
                "high",
            ])
            .is_err()
        );
    }

    #[test]
    fn test_cli_parsing() {
        let args = vec!["sashiko", "--download", "100", "--track", "--no-api"];
        let cli = Cli::parse_from(args);
        assert_eq!(cli.download, Some(100));
        assert!(cli.track);
        assert!(cli.no_api);

        let args = vec!["sashiko"];
        let cli = Cli::parse_from(args);
        assert_eq!(cli.download, None);
        assert!(!cli.track);
        assert!(!cli.no_api);
    }

    #[test]
    fn test_cli_no_ai() {
        let args = vec!["sashiko", "--no-ai"];
        let cli = Cli::parse_from(args);
        assert!(cli.no_ai);

        let args = vec!["sashiko"];
        let cli = Cli::parse_from(args);
        assert!(!cli.no_ai);
    }

    #[test]
    fn test_cli_port() {
        let args = vec!["sashiko", "--port", "8080"];
        let cli = Cli::parse_from(args);
        assert_eq!(cli.port, Some(8080));

        let args = vec!["sashiko"];
        let cli = Cli::parse_from(args);
        assert_eq!(cli.port, None);
    }

    #[test]
    fn test_cli_init() {
        let args = vec!["sashiko", "init", "--path", "/tmp/sashiko.toml", "--force"];
        let cli = Cli::parse_from(args);
        match cli.command {
            Some(Commands::Init {
                path,
                force,
                print,
                prompts,
            }) => {
                assert_eq!(path.as_deref(), Some(Path::new("/tmp/sashiko.toml")));
                assert!(force);
                assert!(!print);
                assert!(!prompts);
            }
            _ => panic!("expected init command"),
        }
    }

    #[test]
    fn test_init_command_writes_settings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sashiko.toml");
        let old_xdg = std::env::var_os("XDG_DATA_HOME");
        unsafe {
            std::env::set_var("XDG_DATA_HOME", temp.path().join("data"));
        }

        handle_init_command(Some(path.clone()), false, false, false).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, DEFAULT_SETTINGS);

        assert!(handle_init_command(Some(path.clone()), false, false, false).is_err());
        handle_init_command(Some(path), true, false, false).unwrap();

        unsafe {
            if let Some(value) = old_xdg {
                std::env::set_var("XDG_DATA_HOME", value);
            } else {
                std::env::remove_var("XDG_DATA_HOME");
            }
        }
    }

    #[test]
    fn test_cli_review() {
        let args = vec!["sashiko", "review"];
        let cli = Cli::parse_from(args);
        match cli.command {
            Some(Commands::Review {
                input,
                report_preexisting,
                agent,
                allow_local_exec,
                ..
            }) => {
                assert_eq!(input, "HEAD");
                assert!(!report_preexisting);
                assert!(!agent);
                assert!(!allow_local_exec);
            }
            _ => panic!("expected review command"),
        }

        let args = vec![
            "sashiko",
            "review",
            "HEAD~2..HEAD",
            "--baseline",
            "main",
            "--no-ai",
            "--resume",
            "--report-preexisting",
            "--format",
            "json",
            "--agent",
            "--allow-local-exec",
            "--color",
            "never",
        ];
        let cli = Cli::parse_from(args);
        match cli.command {
            Some(Commands::Review {
                input,
                baseline,
                settings,
                no_ai,
                resume,
                report_preexisting,
                format,
                agent,
                allow_local_exec,
                color,
                ..
            }) => {
                assert_eq!(input, "HEAD~2..HEAD");
                assert_eq!(baseline.as_deref(), Some("main"));
                assert!(settings.is_none());
                assert!(no_ai);
                assert!(resume);
                assert!(report_preexisting);
                assert!(matches!(format, OutputFormat::Json));
                assert!(agent);
                assert!(allow_local_exec);
                assert!(matches!(color, ColorMode::Never));
            }
            _ => panic!("expected review command"),
        }

        let before = Cli::parse_from(["sashiko", "--effort", "high", "review"]);
        assert_eq!(cli_overrides(&before).effort, Some(EffortMode::High));

        let after = Cli::parse_from(["sashiko", "review", "--effort", "dynamic"]);
        assert_eq!(cli_overrides(&after).effort, Some(EffortMode::Dynamic));
        assert!(!cli_overrides(&after).cheap);

        let cheap = Cli::parse_from(["sashiko", "review", "--cheap"]);
        assert!(cli_overrides(&cheap).cheap);
        assert!(!cli_overrides(&cheap).design);

        let design = Cli::parse_from(["sashiko", "review", "--design"]);
        assert!(cli_overrides(&design).design);
    }

    #[test]
    fn test_write_review_result_renders_design_assessment_section() {
        let result = serde_json::json!({
            "review": {
                "findings": [],
                "design_assessment": {
                    "verdict": "concerns",
                    "verdict_reason": "Module parameter adds driver-specific uAPI.",
                    "problem_statement": "Device resets under heavy polling need configurable rx copybreak thresholds.",
                    "comparison_summary": "Ethtool netlink already exposes rx-copybreak.",
                    "concerns": [
                        {
                            "category": "interface",
                            "patch_index": 1,
                            "disposition": "stands",
                            "significance": "important",
                            "confidence": "high",
                            "summary": "Exposes rx_copybreak via module_param instead of ethtool.",
                            "request": "Implement tunable RX_COPYBREAK via ethtool_ops.",
                            "quote": "module_param(rx_copybreak, uint, 0644);",
                            "anchors": [
                                {
                                    "kind": "maintainer_note",
                                    "ref": "netdev.md",
                                    "quote": "Do not add new module parameters in network drivers."
                                }
                            ],
                            "reasoning": "Violates netdev uAPI policy."
                        }
                    ],
                    "all_candidates": [],
                    "dismissed_concerns": []
                }
            },
            "tokens_in": 100,
            "tokens_out": 20,
            "tokens_cached": 50
        });

        let mut buf = termcolor::Buffer::no_color();
        write_review_result(&mut buf, &result, "HEAD", false).unwrap();
        let text = String::from_utf8(buf.into_inner()).unwrap();
        assert!(text.contains("\nNo bug findings.\n"));
        assert!(text.contains("Design Assessment (experimental): concerns"));
        assert!(text.contains("[IMPORTANT | interface] Patch 1: Exposes rx_copybreak"));
        assert!(text.contains("Request: Implement tunable RX_COPYBREAK via ethtool_ops."));
        assert!(text.contains("Anchor (maintainer_note netdev.md): Do not add new module"));
        assert!(!result_has_high_or_critical_findings(&result));
    }

    #[test]
    fn test_cli_benchmark() {
        let positional = Cli::parse_from([
            "sashiko",
            "benchmark",
            "projects/linux/benchmarks/benchmark_tiny.json",
        ]);
        match &positional.command {
            Some(Commands::Benchmark {
                file,
                file_flag,
                analyze_only,
                output_dir,
                ..
            }) => {
                assert_eq!(
                    file.as_deref(),
                    Some(Path::new("projects/linux/benchmarks/benchmark_tiny.json"))
                );
                assert!(file_flag.is_none());
                assert!(!analyze_only);
                assert_eq!(output_dir, Path::new("benchmarks/runs"));
            }
            _ => panic!("expected benchmark command"),
        }

        let flag = Cli::parse_from([
            "sashiko",
            "benchmark",
            "--file",
            "projects/linux/benchmarks/benchmark_small.json",
            "--analyze-only",
            "--concurrency",
            "4",
            "--ai-provider",
            "claude",
            "--effort",
            "high",
            "--report-preexisting",
            "--format",
            "json",
        ]);
        assert_eq!(cli_overrides(&flag).ai_provider.as_deref(), Some("claude"));
        assert_eq!(cli_overrides(&flag).effort, Some(EffortMode::High));
        match flag.command {
            Some(Commands::Benchmark {
                file,
                file_flag,
                analyze_only,
                concurrency,
                report_preexisting,
                format,
                ..
            }) => {
                assert!(file.is_none());
                assert_eq!(
                    file_flag.as_deref(),
                    Some(Path::new("projects/linux/benchmarks/benchmark_small.json"))
                );
                assert!(analyze_only);
                assert_eq!(concurrency, Some(4));
                assert!(report_preexisting);
                assert!(matches!(format, OutputFormat::Json));
            }
            _ => panic!("expected benchmark command"),
        }
    }

    fn codex_test_checkout(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        assert!(
            sashiko::git_cmd::in_dir(dir)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
    }

    fn codex_routes_restricted(args: &[&str], cwd: &Path, path: &Path, repo: &str) -> bool {
        let cli = Cli::try_parse_from(args).unwrap();
        let mut settings: Settings = serde_json::from_value(serde_json::json!({
            "ai": {"provider": "codex-cli", "model": "test"},
            "git": {"repository_path": repo},
            "review": {"concurrency": 1}
        }))
        .unwrap();
        settings.apply_overrides(cli_overrides(&cli));
        uses_checkout_codex_settings(cli.command.as_ref().unwrap(), path, &settings, cwd)
    }

    #[test]
    fn codex_routes_follow_the_review_target_and_effective_provider() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let cwd = tmp.path().join("invocation");
        let repo = tmp.path().join("target");
        codex_test_checkout(&cwd);
        codex_test_checkout(&repo);
        let operator = tmp.path().join("Settings.toml");
        let invocation = cwd.join("Settings.toml");
        let local = repo.join("Settings.toml");
        let restricted = |args: &[&str], path: &Path| {
            let mut args = args.to_vec();
            args.extend(["--repo", repo.to_str().unwrap()]);
            codex_routes_restricted(&args, &cwd, path, cwd.to_str().unwrap())
        };
        for args in [
            &["sashiko", "worker"][..],
            &["sashiko", "scan", "drivers"],
            &["sashiko", "bugs", "evaluate-security", "--all"],
            &["sashiko", "benchmark", "suite.json"],
        ] {
            assert!(!restricted(args, &operator), "{args:?}");
            assert!(restricted(args, &invocation), "{args:?}");
            assert!(restricted(args, &local), "{args:?}");
        }
        assert!(restricted(
            &["sashiko", "worker", "--ai-provider", "agy-acp"],
            &local
        ));
        let mut settings: Settings = serde_json::from_value(serde_json::json!({
            "ai":{"provider":"agy-acp","model":"test","agy_acp":{"binary":"custom"}},
            "git":{"repository_path":repo},
            "review":{"concurrency":1}
        }))
        .unwrap();
        restrict_checkout_agy(&mut settings, true);
        assert_eq!(settings.ai.agy_acp.as_ref().unwrap().binary, "custom");
        restrict_checkout_agy(&mut settings, false);
        assert_eq!(settings.ai.agy_acp.unwrap().binary, "agy");
        for provider in ["stdio-claude", "stdio-gemini", "stdio-agy-acp"] {
            assert!(!restricted(
                &["sashiko", "worker", "--ai-provider", provider],
                &local
            ));
        }
        // Analysis ignores --repo, so it does not read the target checkout.
        assert!(!restricted(
            &["sashiko", "benchmark", "suite.json", "--analyze-only"],
            &local
        ));
    }

    #[test]
    fn codex_routes_worker_checks_the_reused_worktree() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let cwd = tmp.path().join("invocation");
        let repo = tmp.path().join("repository");
        let reused = tmp.path().join("reused");
        for dir in [&cwd, &repo, &reused] {
            codex_test_checkout(dir);
        }
        let args = [
            "sashiko",
            "worker",
            "--repo",
            repo.to_str().unwrap(),
            "--reuse-worktree",
            reused.to_str().unwrap(),
        ];
        for dir in [&reused, &repo, &cwd] {
            assert!(
                codex_routes_restricted(&args, &cwd, &dir.join("Settings.toml"), ""),
                "{dir:?}"
            );
        }
        assert!(!codex_routes_restricted(
            &args,
            &cwd,
            &tmp.path().join("operator.toml"),
            ""
        ));
    }

    const DATABASE_COMMANDS: &[&[&str]] = &[
        &["sashiko", "benchmark", "suite.json", "--analyze-only"],
        &["sashiko", "bugs", "evaluate-security", "--all"],
    ];

    #[test]
    fn codex_routes_check_the_invocation_checkout_independently_of_the_target() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let checkout = tmp.path().join("invocation");
        let cwd = checkout.join("subdir");
        let target = tmp.path().join("target");
        codex_test_checkout(&checkout);
        codex_test_checkout(&target);
        std::fs::create_dir(&cwd).unwrap();
        let missing = tmp.path().join("third_party/linux");
        let operator = tmp.path().join("operator.toml");
        // A worker reads settings from the invocation checkout even if
        // the file leaves the repository blank or names a different one.
        for repo in ["", target.to_str().unwrap()] {
            assert!(codex_routes_restricted(
                &["sashiko", "worker"],
                &cwd,
                &checkout.join("Settings.toml"),
                repo
            ));
        }
        for args in DATABASE_COMMANDS {
            for repo in ["", missing.to_str().unwrap(), target.to_str().unwrap()] {
                for local in [cwd.join("Settings.toml"), checkout.join("Settings.toml")] {
                    assert!(
                        codex_routes_restricted(args, &cwd, &local, repo),
                        "{args:?} {repo}"
                    );
                }
                assert!(
                    !codex_routes_restricted(args, &cwd, &operator, repo),
                    "{args:?} {repo}"
                );
            }
            assert!(codex_routes_restricted(
                args,
                &cwd,
                &target.join("Settings.toml"),
                target.to_str().unwrap()
            ));
        }
    }

    #[test]
    fn codex_routes_check_the_checkout_containing_a_bare_repository() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let checkout = tmp.path().join("checkout");
        codex_test_checkout(&checkout);
        let bare = checkout.join("mirror.git");
        assert!(
            sashiko::git_cmd::in_dir(&checkout)
                .args(["init", "-q", "--bare", "mirror.git"])
                .status()
                .unwrap()
                .success()
        );
        let local = checkout.join("Settings.toml");
        let operator = tmp.path().join("operator.toml");
        for args in [
            &["sashiko", "review"][..],
            &[
                "sashiko", "notes", "build", "--unit", "a", "--out", "out", "--set", "test",
            ],
        ] {
            assert!(codex_routes_restricted(args, &bare, &local, ""));
            assert!(!codex_routes_restricted(args, &bare, &operator, ""));
        }
        let cwd = tmp.path().join("invocation");
        codex_test_checkout(&cwd);
        let args = ["sashiko", "worker", "--repo", bare.to_str().unwrap()];
        assert!(codex_routes_restricted(&args, &cwd, &local, ""));
        assert!(!codex_routes_restricted(&args, &cwd, &operator, ""));

        let worker =
            Cli::try_parse_from(args.into_iter().chain(["--trust-daemon-file-docs"])).unwrap();
        for (path, strip) in [(&local, true), (&operator, false)] {
            assert_eq!(
                should_strip_repo_local_docs_in(
                    worker.command.as_ref().unwrap(),
                    path,
                    None,
                    &cwd,
                    None,
                ),
                strip
            );
        }
    }

    #[test]
    fn codex_routes_recognize_a_standalone_bare_repo() {
        // Prefer TMPDIR, but an enclosing checkout would make both local
        // paths look repo-local. Some sandboxes do not provide /tmp at all.
        let outside_repo = |tmp: &tempfile::TempDir| {
            tmp.path().canonicalize().is_ok_and(|path| {
                !path.ancestors().any(|dir| {
                    dir.join(".git").try_exists().unwrap_or(true)
                        || dir.join("HEAD").try_exists().unwrap_or(true)
                            && dir.join("objects").try_exists().unwrap_or(true)
                })
            })
        };
        let Some(tmp) = tempfile::tempdir()
            .ok()
            .filter(outside_repo)
            .or_else(|| tempfile::tempdir_in("/tmp").ok().filter(outside_repo))
        else {
            eprintln!("skipping standalone paths: no writable temporary directory outside Git");
            return;
        };
        let root = tmp.path().canonicalize().unwrap();
        let bare = root.join("bare.git");
        assert!(
            sashiko::git_cmd::in_dir(&root)
                .args(["init", "-q", "--bare", "bare.git"])
                .status()
                .unwrap()
                .success()
        );
        assert!(Settings::config_in_worktree(
            &bare.join("Settings.toml"),
            &bare
        ));
        assert!(!Settings::config_in_worktree(
            &root.join("operator.toml"),
            &bare
        ));

        let plain = root.join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert!(Settings::resolved_in_target_repo(
            Some(&root.join("operator.toml")),
            &plain
        ));
        std::fs::write(plain.join("HEAD"), "").unwrap();
        assert!(!Settings::config_in_worktree(
            &plain.join("Settings.toml"),
            &plain
        ));
    }

    #[test]
    fn codex_routes_check_past_nested_bare_markers() {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let checkout = tmp.path().join("checkout");
        codex_test_checkout(&checkout);
        let sub = checkout.join("sub");
        std::fs::create_dir_all(sub.join("objects")).unwrap();
        std::fs::write(sub.join("HEAD"), "").unwrap();
        assert!(Settings::config_in_worktree(
            &checkout.join("Settings.toml"),
            &sub
        ));
        assert!(Settings::config_in_worktree(
            &sub.join("Settings.toml"),
            &sub
        ));
        let operator = tmp.path().join("operator.toml");
        assert!(!Settings::config_in_worktree(&operator, &sub));
        let unreadable = checkout.join("unreadable");
        std::fs::create_dir(&unreadable).unwrap();
        std::os::unix::fs::symlink("HEAD", unreadable.join("HEAD")).unwrap();
        assert!(Settings::config_in_worktree(&operator, &unreadable));
    }

    #[test]
    fn codex_routes_resolve_local_roots_and_ignore_remote_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // TMPDIR can be in another checkout. Give the invocation its own
        // boundary, separate from both the operator and target paths.
        let cwd = root.join("invocation");
        codex_test_checkout(&cwd);
        let operator = codex_operator_home(&root).join("operator.toml");
        let bare = root.join("bare.git");
        std::fs::create_dir(&bare).unwrap();
        assert!(
            sashiko::git_cmd::in_dir(&bare)
                .args(["init", "-q", "--bare"])
                .status()
                .unwrap()
                .success()
        );
        let local = bare.join("Settings.toml");
        let repo = bare.to_str().unwrap();
        for args in [
            &["sashiko", "scan", "drivers", "--repo", repo][..],
            &["sashiko", "worker", "--repo", repo],
            &[
                "sashiko",
                "benchmark",
                "suite.json",
                "--repo",
                "https://example.com/repo.git",
            ],
        ] {
            assert!(!codex_routes_restricted(args, &cwd, &operator, repo));
            assert!(codex_routes_restricted(args, &cwd, &local, repo));
        }
        assert!(Settings::resolved_in_target_repo(
            Some(&operator),
            &cwd.join("absent")
        ));
        assert!(Settings::resolved_in_target_repo(
            Some(&operator),
            &cwd.join(".git")
        ));
        let target = root.join("target");
        let elsewhere = root.join("elsewhere");
        codex_test_checkout(&target);
        std::fs::create_dir(&elsewhere).unwrap();
        assert!(
            sashiko::git_cmd::in_dir(&target)
                .args(["config", "core.worktree"])
                .arg(&elsewhere)
                .status()
                .unwrap()
                .success()
        );
        for dir in [&target, &elsewhere] {
            assert!(Settings::resolved_in_target_repo(
                Some(&dir.join("Settings.toml")),
                &target
            ));
        }
        assert!(!Settings::resolved_in_target_repo(Some(&operator), &target));
        let benchmark = ["sashiko", "benchmark", "suite.json"];
        let target = target.to_str().unwrap();
        let local = elsewhere.join("Settings.toml");
        for extra in [
            &[][..],
            &["--repo", "https://example.com/repo.git"],
            &["--repo", target],
        ] {
            let args = [&benchmark[..], extra].concat();
            let configured = if extra.last() == Some(&target) {
                repo
            } else {
                target
            };
            assert!(codex_routes_restricted(&args, &cwd, &local, configured));
            assert!(!codex_routes_restricted(&args, &cwd, &operator, configured));
        }
        for missing in ["", root.join("missing").to_str().unwrap()] {
            assert!(codex_routes_restricted(
                &benchmark, &cwd, &operator, missing
            ));
        }
    }

    fn codex_operator_home(dir: &Path) -> &Path {
        // TMPDIR can itself be in a checkout. Only test the paths, never
        // read or write the operator file outside the temporary directory.
        dir.ancestors()
            .filter(|dir| dir.join(".git").exists())
            .last()
            .and_then(Path::parent)
            .unwrap_or(dir)
    }

    #[test]
    fn codex_routes_allow_operator_settings_outside_a_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let home = codex_operator_home(&dir);
        let operator = home.join(".config/sashiko.toml");
        let checkout = tmp.path().join("invocation");
        codex_test_checkout(&checkout);
        let missing = tmp.path().join("third_party/linux");
        for args in [&["sashiko", "worker"][..], &["sashiko", "scan", "drivers"]] {
            let mut args = args.to_vec();
            args.extend(["--repo", checkout.to_str().unwrap()]);
            assert!(!codex_routes_restricted(&args, home, &operator, ""));
        }
        for args in DATABASE_COMMANDS {
            // A checkout cannot grant itself trust by naming a plain directory.
            assert!(codex_routes_restricted(
                args,
                &checkout,
                &checkout.join("Settings.toml"),
                home.to_str().unwrap()
            ));
            for repo in ["", missing.to_str().unwrap(), home.to_str().unwrap()] {
                assert!(
                    !codex_routes_restricted(args, home, &operator, repo),
                    "{args:?} {repo}"
                );
            }
        }
    }

    #[test]
    fn test_benchmark_target_repo_for_docs_ignores_urls_and_empty_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let local_cli_repo = tmp.path().join("cli_repo");
        let local_cfg_repo = tmp.path().join("cfg_repo");
        std::fs::create_dir_all(&local_cli_repo).unwrap();
        std::fs::create_dir_all(&local_cfg_repo).unwrap();
        let cli_str = local_cli_repo.to_str().unwrap();
        let cfg_str = local_cfg_repo.to_str().unwrap();

        // Existing local --repo wins over configured repository_path.
        assert_eq!(
            benchmark_target_repo_for_docs(Some(cli_str), Some(cfg_str)),
            Some(local_cli_repo)
        );
        // SCP-style URLs, scheme URLs, and blank --repo fall back to configured local repo.
        for remote_or_empty in [
            "user@host:linux.git",
            "mirror:linux.git",
            "https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git",
            "git@github.com:org/repo.git",
            "",
            "   ",
        ] {
            assert_eq!(
                benchmark_target_repo_for_docs(Some(remote_or_empty), Some(cfg_str)),
                Some(local_cfg_repo.clone()),
                "failed for --repo={remote_or_empty:?}"
            );
            assert_eq!(
                benchmark_target_repo_for_docs(Some(remote_or_empty), None),
                None,
                "expected None without configured repo for --repo={remote_or_empty:?}"
            );
        }
        // Non-existent configured repository_path returns None.
        let missing = tmp.path().join("does_not_exist");
        assert_eq!(
            benchmark_target_repo_for_docs(Some("mirror:linux.git"), missing.to_str()),
            None
        );
    }

    #[test]
    fn test_docs_trust_dispatch_across_commands_and_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let invocation = tmp.path().join("invocation");
        let target = tmp.path().join("target");
        let reused = tmp.path().join("reused");
        for dir in [&invocation, &target, &reused] {
            codex_test_checkout(dir);
        }
        let operator_cfg = tmp.path().join("operator.toml");
        let inv_cfg = invocation.join("Settings.toml");
        let target_cfg = target.join("Settings.toml");
        let reused_cfg = reused.join("Settings.toml");
        for cfg in [&operator_cfg, &inv_cfg, &target_cfg, &reused_cfg] {
            std::fs::write(cfg, "").unwrap();
        }
        let target_str = target.to_str().unwrap();
        let reused_str = reused.to_str().unwrap();

        let strip_for = |args: &[&str],
                         settings_path: &Path,
                         configured_repo: Option<&str>,
                         cwd: &Path,
                         cwd_top: Option<&Path>|
         -> bool {
            let cli = Cli::try_parse_from(args).unwrap();
            should_strip_repo_local_docs_in(
                cli.command.as_ref().unwrap(),
                settings_path,
                configured_repo,
                cwd,
                cwd_top,
            )
        };

        // 1. Review trusts out-of-tree config and strips checkout config.
        assert!(!strip_for(
            &["sashiko", "review", "HEAD"],
            &operator_cfg,
            None,
            &invocation,
            None,
        ));
        assert!(strip_for(
            &["sashiko", "review", "HEAD"],
            &inv_cfg,
            None,
            &invocation,
            None,
        ));

        // 2. Scan and Benchmark check both invocation checkout and target repo.
        for args in [
            vec!["sashiko", "scan", "--repo", target_str, "drivers"],
            vec!["sashiko", "benchmark", "--repo", target_str, "suite.json"],
        ] {
            assert!(
                !strip_for(&args, &operator_cfg, None, &invocation, Some(&invocation)),
                "{args:?}"
            );
            assert!(
                strip_for(&args, &inv_cfg, None, &invocation, Some(&invocation)),
                "{args:?}"
            );
            assert!(
                strip_for(&args, &target_cfg, None, &invocation, Some(&invocation)),
                "{args:?}"
            );
        }

        // Scan without --repo falls back to cwd git toplevel, then configured repo.
        assert!(strip_for(
            &["sashiko", "scan", "drivers"],
            &target_cfg,
            None,
            &invocation,
            Some(&target),
        ));
        assert!(strip_for(
            &["sashiko", "scan", "drivers"],
            &target_cfg,
            Some(target_str),
            &invocation,
            None,
        ));

        // 3. Worker: --ignore-file-docs always strips and suppresses duplicate warning.
        let ignore_cli = Cli::try_parse_from([
            "sashiko",
            "worker",
            "--repo",
            target_str,
            "--ignore-file-docs",
        ])
        .unwrap();
        assert!(should_strip_repo_local_docs_in(
            ignore_cli.command.as_ref().unwrap(),
            &operator_cfg,
            None,
            &invocation,
            None,
        ));
        assert!(should_suppress_worker_docs_warn(
            ignore_cli.command.as_ref()
        ));

        // 4. Worker: --trust-daemon-file-docs allows daemon cwd config when outside
        // target repo and reused worktree, rejects configs inside either, and fails
        // closed when no target repo is known.
        let trust_args = [
            "sashiko",
            "worker",
            "--repo",
            target_str,
            "--reuse-worktree",
            reused_str,
            "--trust-daemon-file-docs",
        ];
        assert!(!strip_for(&trust_args, &inv_cfg, None, &invocation, None));
        assert!(!strip_for(
            &trust_args,
            &operator_cfg,
            None,
            &invocation,
            None
        ));
        assert!(strip_for(&trust_args, &target_cfg, None, &invocation, None));
        assert!(strip_for(&trust_args, &reused_cfg, None, &invocation, None));
        assert!(strip_for(
            &["sashiko", "worker", "--trust-daemon-file-docs"],
            &operator_cfg,
            None,
            &invocation,
            None,
        ));

        // 5. Default worker strips configs inside invocation, target, or reused worktree,
        // and trusts out-of-tree configs.
        let default_worker_args = [
            "sashiko",
            "worker",
            "--repo",
            target_str,
            "--reuse-worktree",
            reused_str,
        ];
        let default_worker_cli = Cli::try_parse_from(default_worker_args).unwrap();
        assert!(!should_suppress_worker_docs_warn(
            default_worker_cli.command.as_ref()
        ));
        assert!(!strip_for(
            &default_worker_args,
            &operator_cfg,
            None,
            &invocation,
            None,
        ));
        for untrusted in [&inv_cfg, &target_cfg, &reused_cfg] {
            assert!(
                strip_for(&default_worker_args, untrusted, None, &invocation, None),
                "expected untrusted for {untrusted:?}"
            );
        }

        // 6. Commands that never load review.docs (e.g. init) do not strip.
        assert!(!strip_for(
            &["sashiko", "init"],
            &inv_cfg,
            None,
            &invocation,
            None,
        ));
    }

    #[test]
    fn test_cli_worker_hidden_command() {
        let args = vec![
            "sashiko",
            "worker",
            "--baseline",
            "HEAD~1",
            "--review-patch-index",
            "2",
            "--no-ai",
            "--agent",
            "--ignore-file-docs",
        ];
        let cli = Cli::parse_from(args);
        match cli.command {
            Some(Commands::Worker {
                baseline,
                review_patch_index,
                no_ai,
                agent,
                ignore_file_docs,
                trust_daemon_file_docs,
                ..
            }) => {
                assert_eq!(baseline.as_deref(), Some("HEAD~1"));
                assert_eq!(review_patch_index, Some(2));
                assert!(no_ai);
                assert!(agent);
                assert!(ignore_file_docs);
                assert!(!trust_daemon_file_docs);
            }
            _ => panic!("expected worker command"),
        }

        let trusted = Cli::parse_from(["sashiko", "worker", "--trust-daemon-file-docs"]);
        match trusted.command {
            Some(Commands::Worker {
                ignore_file_docs,
                trust_daemon_file_docs,
                ..
            }) => {
                assert!(!ignore_file_docs);
                assert!(trust_daemon_file_docs);
            }
            _ => panic!("expected worker command"),
        }
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_identify_subsystems() {
        // Test known subsystem
        let to = "linux-kernel@vger.kernel.org";
        let cc = "netdev@vger.kernel.org";
        let subsystems = identify_subsystems(to, cc, &[]);
        assert!(subsystems.contains(&(
            "LKML".to_string(),
            "linux-kernel@vger.kernel.org".to_string()
        )));
        assert!(subsystems.contains(&("netdev".to_string(), "netdev@vger.kernel.org".to_string())));

        // Test fallback
        let to = "unknown-list@vger.kernel.org";
        let cc = "";
        let subsystems = identify_subsystems(to, cc, &[]);
        assert!(subsystems.contains(&(
            "unknown-list".to_string(),
            "unknown-list@vger.kernel.org".to_string()
        )));

        // Test mixed
        let to = "linux-usb@vger.kernel.org, random-user@example.com";
        let cc = "bpf@vger.kernel.org";
        let subsystems = identify_subsystems(to, cc, &[]);
        assert!(subsystems.contains(&(
            "linux-usb".to_string(),
            "linux-usb@vger.kernel.org".to_string()
        )));
        assert!(subsystems.contains(&("bpf".to_string(), "bpf@vger.kernel.org".to_string())));
        // random-user should be ignored as it doesn't match list patterns
        assert_eq!(subsystems.len(), 2);

        // Test linux-mm
        let to = "linux-mm@kvack.org";
        let subsystems = identify_subsystems(to, "", &[]);
        assert!(subsystems.contains(&("linux-mm".to_string(), "linux-mm@kvack.org".to_string())));

        // Test freedesktop, osuosl, open-mesh, and display-name wrapped list addresses
        let to = "DRI Devel <dri-devel@lists.freedesktop.org>, intel-wired-lan@lists.osuosl.org";
        let cc = "b.a.t.m.a.n@lists.open-mesh.org";
        let subsystems = identify_subsystems(to, cc, &[]);
        assert!(subsystems.contains(&(
            "dri-devel".to_string(),
            "dri-devel@lists.freedesktop.org".to_string()
        )));
        assert!(subsystems.contains(&(
            "intel-wired-lan".to_string(),
            "intel-wired-lan@lists.osuosl.org".to_string()
        )));
        assert!(subsystems.contains(&(
            "b.a.t.m.a.n".to_string(),
            "b.a.t.m.a.n@lists.open-mesh.org".to_string()
        )));

        // GCC shared domain: public mailing lists match, personal developer emails do not.
        let gcc_to = "gcc-patches@gcc.gnu.org, fortran@gcc.gnu.org";
        let gcc_cc = "Jakub Jelinek <jakub@gcc.gnu.org>, rguenth@gcc.gnu.org";
        let gcc_subsystems = identify_subsystems(gcc_to, gcc_cc, &[]);
        assert_eq!(
            gcc_subsystems,
            vec![
                ("fortran".to_string(), "fortran@gcc.gnu.org".to_string()),
                (
                    "gcc-patches".to_string(),
                    "gcc-patches@gcc.gnu.org".to_string()
                ),
            ]
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_identify_subsystems_custom_and_fallback() {
        let custom_mapping = vec![sashiko::settings::SubsystemMapping {
            pattern: ".*custom-list@example.com.*".to_string(),
            name: "Custom".to_string(),
        }];

        // Test that a known default list is still identified even with custom mappings present.
        let to = "netdev@vger.kernel.org";
        let cc = "custom-list@example.com";
        let subsystems = identify_subsystems(to, cc, &custom_mapping);

        assert_eq!(subsystems.len(), 2); // Both custom and default should be found
        assert!(subsystems.contains(&("netdev".to_string(), "netdev@vger.kernel.org".to_string())));
        assert!(
            subsystems.contains(&("Custom".to_string(), "custom-list@example.com".to_string()))
        );

        // Display-name spoofing must not match custom rules or known mailing lists.
        let spoofed = identify_subsystems(
            "\"<custom-list@example.com>\" <evil@example.org>",
            "\"<bpf@vger.kernel.org>\" <evil2@example.org>, bpf@vger.kernel.org <evil3@example.org>",
            &custom_mapping,
        );
        assert!(spoofed.is_empty(), "got {spoofed:?}");
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_identify_subsystems_from_paths() {
        let mapping = vec![sashiko::settings::SubsystemMapping {
            pattern: "^drivers/usb/.*".to_string(),
            name: "usb".to_string(),
        }];

        let paths = vec![
            "drivers/usb/core/devio.c".to_string(),
            "README.md".to_string(),
        ];
        let subsystems = identify_subsystems_from_paths(&paths, &mapping);

        assert_eq!(subsystems.len(), 1);
        assert!(subsystems.contains(&("usb".to_string(), "usb@forge.local".to_string())));
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_calculate_embargo_hours() {
        use sashiko::email_policy::{DefaultListPolicy, EmailPolicyConfig, MailingListPolicy};
        use std::collections::HashMap;

        let mut lists_policy = HashMap::new();
        lists_policy.insert(
            "netdev@vger.kernel.org".to_string(),
            MailingListPolicy {
                embargo_hours: Some(24),
                subject_prefixes: vec!["net".to_string(), "net-next".to_string()],
                ..Default::default()
            },
        );
        lists_policy.insert(
            "bpf@vger.kernel.org".to_string(),
            MailingListPolicy {
                embargo_hours: Some(0),
                subject_prefixes: vec!["bpf".to_string(), "bpf-next".to_string()],
                ..Default::default()
            },
        );
        lists_policy.insert(
            "dri-devel@lists.freedesktop.org".to_string(),
            MailingListPolicy {
                ..Default::default()
            },
        );

        let policy = EmailPolicyConfig {
            defaults: DefaultListPolicy {
                embargo_hours: 1,
                ..Default::default()
            },
            lists: lists_policy,
        };

        // Case 1: No matching subsystems -> falls back to default
        let subs = vec![(
            "LKML".to_string(),
            "linux-kernel@vger.kernel.org".to_string(),
        )];
        assert_eq!(
            calculate_embargo_hours("[PATCH some-tree 1/2] foo", &subs, &policy),
            1
        );

        // Case 2: Single match
        let subs = vec![("netdev".to_string(), "netdev@vger.kernel.org".to_string())];
        assert_eq!(
            calculate_embargo_hours("[PATCH net-next v3 1/2] foo", &subs, &policy),
            24
        );

        // Case 3: Multiple matches without subject prefix -> takes minimum
        let subs = vec![
            ("netdev".to_string(), "netdev@vger.kernel.org".to_string()),
            ("bpf".to_string(), "bpf@vger.kernel.org".to_string()),
        ];
        assert_eq!(
            calculate_embargo_hours("[PATCH 1/2] foo", &subs, &policy),
            0
        );

        // Case 4: Multiple matches with subject prefix match for net -> uses net
        let subs = vec![
            ("netdev".to_string(), "netdev@vger.kernel.org".to_string()),
            ("bpf".to_string(), "bpf@vger.kernel.org".to_string()),
        ];
        assert_eq!(
            calculate_embargo_hours("[PATCH net-next v3 1/2] foo", &subs, &policy),
            24
        );

        // Case 5: Multiple matches with subject prefix match for bpf -> uses bpf
        let subs = vec![
            ("netdev".to_string(), "netdev@vger.kernel.org".to_string()),
            ("bpf".to_string(), "bpf@vger.kernel.org".to_string()),
        ];
        assert_eq!(
            calculate_embargo_hours("[RFC PATCH bpf-next] foo", &subs, &policy),
            0
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_resolve_list_delay_hours_for_respin_pacing() {
        use sashiko::email_policy::{DefaultListPolicy, EmailPolicyConfig, MailingListPolicy};
        use std::collections::HashMap;

        let mut lists = HashMap::new();
        lists.insert(
            "netdev@vger.kernel.org".to_string(),
            MailingListPolicy {
                embargo_hours: Some(24),
                respin_pacing_hours: Some(48),
                subject_prefixes: vec!["net".to_string(), "net-next".to_string()],
                ..Default::default()
            },
        );
        lists.insert(
            "bpf@vger.kernel.org".to_string(),
            MailingListPolicy {
                embargo_hours: Some(0),
                respin_pacing_hours: Some(0),
                subject_prefixes: vec!["bpf".to_string(), "bpf-next".to_string()],
                ..Default::default()
            },
        );
        lists.insert(
            "linux-mm@kvack.org".to_string(),
            MailingListPolicy {
                subject_prefixes: vec!["mm".to_string()],
                ..Default::default()
            },
        );

        let policy = EmailPolicyConfig {
            defaults: DefaultListPolicy::default(),
            lists,
        };
        let resolve = |subj: &str, subs: &[(String, String)]| {
            resolve_list_delay_hours(
                subj,
                subs,
                &policy,
                policy.defaults.respin_pacing_hours,
                |sp| sp.respin_pacing_hours,
            )
        };

        // List without explicit respin_pacing_hours inherits default 24h even with matching prefix.
        let mm = vec![("mm".to_string(), "linux-mm@kvack.org".to_string())];
        assert_eq!(resolve("[PATCH mm v2] foo", &mm), 24);

        // Cross-posted without matching prefix takes min (explicit 0 disables pacing).
        let both = vec![
            ("netdev".to_string(), "netdev@vger.kernel.org".to_string()),
            ("bpf".to_string(), "bpf@vger.kernel.org".to_string()),
        ];
        assert_eq!(resolve("[PATCH v2] foo", &both), 0);

        // Spoofed display names and substring lookalikes must not trigger a list's 0h override.
        let spoofed = vec![
            ("netdev".to_string(), "netdev@vger.kernel.org".to_string()),
            (
                "evil".to_string(),
                "\"<bpf@vger.kernel.org>\" <evil@example.org>".to_string(),
            ),
            (
                "lookalike".to_string(),
                "not-bpf@vger.kernel.org".to_string(),
            ),
            ("from git".to_string(), "git-import".to_string()),
        ];
        assert_eq!(resolve("[PATCH v2] foo", &spoofed), 48);

        // Subject prefix selects the targeted list when it sets respin_pacing_hours.
        assert_eq!(resolve("[PATCH net-next v2] foo", &both), 48);
        assert_eq!(resolve("[PATCH bpf-next v2] foo", &both), 0);
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_nntp_ingestor_enabled_with_forge() {
        let mut settings = Settings::new().unwrap();
        settings.forge.enabled = true;
        settings.forge.disable_nntp = false;
        assert!(should_start_nntp_ingestor(&settings));
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_nntp_ingestor_disabled_by_default_with_forge() {
        let mut settings = Settings::new().unwrap();
        settings.forge.enabled = true;
        settings.forge.disable_nntp = true; // This is the default
        assert!(!should_start_nntp_ingestor(&settings));
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_nntp_ingestor_disabled_when_nntp_config_omitted() {
        let mut settings = Settings::new().unwrap();
        settings.nntp.server = String::new();
        settings.forge.enabled = false;
        assert!(!should_start_nntp_ingestor(&settings));
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_resolve_root_msg_id() {
        assert_eq!(
            resolve_root_msg_id(MessageSource::Nntp, "foo@bar.com"),
            "foo@bar.com"
        );
        assert_eq!(
            resolve_root_msg_id(MessageSource::ApiFetchThread, "foo@bar.com"),
            "foo@bar.com"
        );
        assert_eq!(
            resolve_root_msg_id(MessageSource::GitArchive, "foo@bar.com"),
            "foo@bar.com"
        );
        assert_eq!(
            resolve_root_msg_id(MessageSource::ApiInject, "sashiko-123"),
            "sashiko-123"
        );
        assert_eq!(
            resolve_root_msg_id(MessageSource::GitFetch, "abc123_sha"),
            "abc123_sha@sashiko.local"
        );
        assert_eq!(
            resolve_root_msg_id(MessageSource::GitImport, "range_a_b"),
            "range_a_b@sashiko.local"
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_is_strict_author() {
        assert!(is_strict_author(MessageSource::Nntp, 1));
        assert!(is_strict_author(MessageSource::Nntp, 6));
        assert!(!is_strict_author(MessageSource::ApiFetchThread, 6)); // Lenient for series
        assert!(!is_strict_author(MessageSource::GitFetch, 6)); // Lenient for series
        assert!(is_strict_author(MessageSource::GitFetch, 1)); // Strict for singleton

        assert!(!is_strict_author(MessageSource::GitImport, 6));
        assert!(is_strict_author(MessageSource::GitArchive, 1));
        assert!(is_strict_author(MessageSource::GitArchive, 6));

        assert!(is_strict_author(MessageSource::ApiInject, 1)); // Strict for singleton
        assert!(!is_strict_author(MessageSource::ApiInject, 6)); // Lenient for series
    }

    #[cfg(feature = "server")]
    #[test]
    fn test_format_mr_subject() {
        assert_eq!(
            sashiko::forge::format_mr_subject(
                Some("https://github.com/sashiko-dev/sashiko/pull/502"),
                502,
                1,
                "Fix PR display prefix"
            ),
            "#502: Fix PR display prefix"
        );
        assert_eq!(
            sashiko::forge::format_mr_subject(None, 502, 1, "Fix PR display prefix"),
            "#502: Fix PR display prefix"
        );
        assert_eq!(
            sashiko::forge::format_mr_subject(
                Some("https://gitlab.com/example/repo/-/merge_requests/502"),
                502,
                1,
                "Fix MR display prefix"
            ),
            "!502: Fix MR display prefix"
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_spawn_supervised_worker_restarts_after_panic() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let done_tx = Arc::new(std::sync::Mutex::new(Some(done_tx)));

        let attempts_clone = Arc::clone(&attempts);
        let done_tx_clone = Arc::clone(&done_tx);
        let supervisor = spawn_supervised_worker_with_backoff(
            "TestWorker",
            tokio::time::Duration::from_millis(10),
            move || {
                let attempts = Arc::clone(&attempts_clone);
                let done_tx = Arc::clone(&done_tx_clone);
                async move {
                    let run = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if run == 0 {
                        panic!("simulated worker panic");
                    }
                    if let Some(tx) = done_tx.lock().unwrap().take() {
                        let _ = tx.send(run);
                    }
                    std::future::pending::<()>().await;
                }
            },
        );

        let recovered_run = tokio::time::timeout(tokio::time::Duration::from_secs(2), done_rx)
            .await
            .expect("supervised worker did not restart in time")
            .unwrap();
        assert_eq!(recovered_run, 1);
        supervisor.abort();
    }

    #[cfg(feature = "server")]
    async fn test_db() -> Database {
        let db = Database::new(&sashiko::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        })
        .await
        .unwrap();
        db.migrate().await.unwrap();
        db
    }

    #[cfg(feature = "server")]
    async fn ingest_api_submission(
        source: MessageSource,
        submission_id: &str,
        messages: &[&[u8]],
    ) -> Database {
        let db = test_db().await;
        ingest_api_messages(&db, source, submission_id, messages).await;
        db
    }

    #[cfg(feature = "server")]
    async fn ingest_api_messages(
        db: &Database,
        source: MessageSource,
        submission_id: &str,
        messages: &[&[u8]],
    ) {
        ingest_api_messages_at(db, source, submission_id, messages, 2000).await;
    }

    #[cfg(feature = "server")]
    async fn ingest_api_messages_at(
        db: &Database,
        source: MessageSource,
        submission_id: &str,
        messages: &[&[u8]],
        received_date: i64,
    ) {
        let policy = sashiko::email_policy::EmailPolicyConfig::default();
        let review_settings = Settings::new().unwrap().review;

        for raw in messages {
            let (mut metadata, patch) = sashiko::patch::parse_email(raw).unwrap();
            metadata.received_date = Some(received_date);
            let article = ParsedArticle {
                group: "api-submit".to_string(),
                article_id: submission_id.to_string(),
                source,
                metadata: Some(metadata),
                patch,
                baseline: None,
                failed_error: None,
                skip_filters: None,
                only_filters: None,
                mr_url: None,
                mr_title: None,
                mr_number: None,
                submitter_email: None,
                receipt: None,
            };
            assert_eq!(
                process_parsed_article(
                    db,
                    article,
                    None,
                    &policy,
                    &[],
                    &review_settings,
                    &sashiko::settings::AclSettings::default(),
                )
                .await,
                ProcessStatus::Ingested
            );
        }
    }

    #[cfg(feature = "server")]
    async fn assert_single_patch_submission_resolves(
        db: &Database,
        submission_id: &str,
        identity: &str,
    ) {
        assert_eq!(db.count_patchsets(None, None).await.unwrap(), 1);
        let pending = db.get_pending_patchsets(10).await.unwrap();
        assert_eq!(pending.len(), 1, "the submission must create one patchset");
        assert_eq!(pending[0].total_parts, Some(1));
        assert_eq!(pending[0].received_parts, Some(1));
        assert_eq!(pending[0].message_id.as_deref(), Some(identity));
        let body = db
            .get_message_body(pending[0].message_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        for trailer in [
            "base-commit: 1111111111111111111111111111111111111111",
            "prerequisite-patch-id: 2222222222222222222222222222222222222222",
            "prerequisite-message-id: <prerequisite@example.com>",
            "Based-on: <base@example.com>",
        ] {
            assert!(body.contains(trailer), "review body must retain {trailer}");
        }
        let patchset_id = db
            .find_patchset_id_by_msgid("patch@example.com")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending[0].id, patchset_id);
        for msgid in [submission_id, "patch@example.com", identity] {
            let details = db
                .get_patchset_details_by_msgid(msgid, None, None)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("details must resolve for {msgid}"));
            assert_eq!(details["id"], patchset_id);
            let summary = db
                .get_patchset_summary_by_msgid(msgid, None, None)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("summary must resolve for {msgid}"));
            assert_eq!(summary["id"], patchset_id);
        }
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_api_inject_single_patch_resolves_submission_id() {
        let submission_id = "sashiko-inject-single@sashiko.local";
        let raw = b"Message-ID: <patch@example.com>\r\nFrom: Author <author@example.com>\r\nSubject: [PATCH] Fix a bug\r\n\r\ndiff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\nbase-commit: 1111111111111111111111111111111111111111\nprerequisite-patch-id: 2222222222222222222222222222222222222222\nprerequisite-message-id: <prerequisite@example.com>\nBased-on: <base@example.com>\n";
        let db = ingest_api_submission(MessageSource::ApiInject, submission_id, &[raw]).await;
        assert_single_patch_submission_resolves(&db, submission_id, "patch@example.com").await;
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_api_inject_single_patch_with_cover_resolves_submission_id() {
        let submission_id = "sashiko-inject-cover@sashiko.local";
        let cover: &[u8] = b"Message-ID: <cover@example.com>\r\nFrom: Author <author@example.com>\r\nSubject: [PATCH 0/1] Fix a bug\r\n\r\nCover letter\r\nbase-commit: 1111111111111111111111111111111111111111\nprerequisite-patch-id: 2222222222222222222222222222222222222222\nprerequisite-message-id: <prerequisite@example.com>\nBased-on: <base@example.com>\n";
        let patch: &[u8] = b"Message-ID: <patch@example.com>\r\nFrom: Author <author@example.com>\r\nSubject: [PATCH 1/1] Fix a bug\r\nIn-Reply-To: <cover@example.com>\r\n\r\ndiff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        for messages in [[cover, patch], [patch, cover]] {
            let db =
                ingest_api_submission(MessageSource::ApiInject, submission_id, &messages).await;
            assert_single_patch_submission_resolves(&db, submission_id, "cover@example.com").await;
        }
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_api_fetch_thread_single_patch_keeps_message_identity() {
        let raw = b"Message-ID: <patch@example.com>\r\nFrom: Author <author@example.com>\r\nSubject: [PATCH] Fix a bug\r\n\r\ndiff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
        let db = ingest_api_submission(
            MessageSource::ApiFetchThread,
            "thread-root@example.com",
            &[raw],
        )
        .await;
        let pending = db.get_pending_patchsets(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].message_id.as_deref(), Some("patch@example.com"));
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_api_submit_multipart_without_cover_groups_into_single_patchset() {
        let db_settings = sashiko::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Database::new(&db_settings).await.unwrap();
        db.migrate().await.unwrap();

        let policy = sashiko::email_policy::EmailPolicyConfig::default();
        let mapping = Vec::new();

        let submission_id = "inject-multipart-test".to_string();
        let author = "Test Author <author@example.com>".to_string();

        let article1 = ParsedArticle {
            group: "api-submit".to_string(),
            article_id: submission_id.clone(),
            source: MessageSource::ApiInject,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: "part1@example.com".to_string(),
                subject: "[PATCH 1/2] First part".to_string(),
                author: author.clone(),
                date: 1000,
                received_date: Some(2000),
                in_reply_to: None,
                references: vec![],
                index: 1,
                total: 2,
                to: "linux-kernel@vger.kernel.org".to_string(),
                cc: "".to_string(),
                is_patch_or_cover: true,
                version: None,
                body: "diff 1".to_string(),
            }),
            patch: Some(sashiko::patch::Patch {
                message_id: "part1@example.com".to_string(),
                body: "diff 1".to_string(),
                diff: "diff 1".to_string(),
                part_index: 1,
            }),
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            submitter_email: None,
            receipt: None,
        };

        let article2 = ParsedArticle {
            group: "api-submit".to_string(),
            article_id: submission_id.clone(),
            source: MessageSource::ApiInject,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: "part2@example.com".to_string(),
                subject: "[PATCH 2/2] Second part".to_string(),
                author: author.clone(),
                date: 1001,
                received_date: Some(2001),
                in_reply_to: None,
                references: vec![],
                index: 2,
                total: 2,
                to: "linux-kernel@vger.kernel.org".to_string(),
                cc: "".to_string(),
                is_patch_or_cover: true,
                version: None,
                body: "diff 2".to_string(),
            }),
            patch: Some(sashiko::patch::Patch {
                message_id: "part2@example.com".to_string(),
                body: "diff 2".to_string(),
                diff: "diff 2".to_string(),
                part_index: 2,
            }),
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            submitter_email: None,
            receipt: None,
        };

        let settings = sashiko::settings::Settings::new().unwrap();
        let review_settings = settings.review;

        let status1 = process_parsed_article(
            &db,
            article1,
            None,
            &policy,
            &mapping,
            &review_settings,
            &sashiko::settings::AclSettings::default(),
        )
        .await;
        assert_eq!(status1, ProcessStatus::Ingested);

        let status2 = process_parsed_article(
            &db,
            article2,
            None,
            &policy,
            &mapping,
            &review_settings,
            &sashiko::settings::AclSettings::default(),
        )
        .await;
        assert_eq!(status2, ProcessStatus::Ingested);

        let pending = db.get_pending_patchsets(10).await.unwrap();
        assert_eq!(
            pending.len(),
            1,
            "both parts must merge into a single patchset"
        );
        assert_eq!(pending[0].total_parts, Some(2));
        assert_eq!(pending[0].received_parts, Some(2));
        assert_eq!(pending[0].status.as_deref(), Some("Pending"));
        for msgid in [
            submission_id.as_str(),
            "part1@example.com",
            "part2@example.com",
        ] {
            let details = db
                .get_patchset_details_by_msgid(msgid, None, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(details["id"], pending[0].id);
            let summary = db
                .get_patchset_summary_by_msgid(msgid, None, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(summary["id"], pending[0].id);
        }
    }

    #[test]
    fn test_cli_scan() {
        let args = vec![
            "sashiko",
            "scan",
            "fs/smb/server/",
            "net/core/dev.c",
            "--ref",
            "v6.12",
            "-m",
            "claude-opus-4-7",
            "--concurrency",
            "8",
            "--max-files",
            "50",
            "--max-chunks",
            "20",
            "--exclude",
            "trace.h",
            "--docs",
            "/srv/specs/hw.json",
            "--submit-bugs",
            "--format",
            "json",
        ];
        let cli = Cli::parse_from(args);
        let overrides = cli_overrides(&cli);
        assert_eq!(overrides.effort, None);
        assert_eq!(overrides.ai_model.as_deref(), Some("claude-opus-4-7"));
        assert_eq!(overrides.docs, vec!["/srv/specs/hw.json".to_string()]);
        match cli.command {
            Some(Commands::Scan {
                paths,
                git_ref,
                model,
                concurrency,
                max_files,
                max_chunks,
                exclude,
                min_severity,
                submit_bugs,
                docs,
                format,
                ..
            }) => {
                assert_eq!(
                    paths,
                    vec![
                        PathBuf::from("fs/smb/server/"),
                        PathBuf::from("net/core/dev.c")
                    ]
                );
                assert_eq!(git_ref.as_deref(), Some("v6.12"));
                assert_eq!(model.as_deref(), Some("claude-opus-4-7"));
                assert_eq!(concurrency, 8);
                assert_eq!(max_files, 50);
                assert_eq!(max_chunks, Some(20));
                assert_eq!(exclude, vec!["trace.h".to_string()]);
                assert_eq!(docs, vec![PathBuf::from("/srv/specs/hw.json")]);
                assert_eq!(min_severity, sashiko::db::SeverityFloor::Medium);
                assert!(submit_bugs);
                assert!(matches!(format, OutputFormat::Json));
            }
            _ => panic!("expected scan command"),
        }

        let cli_high = Cli::parse_from([
            "sashiko",
            "scan",
            "mm/memcontrol.c",
            "--min-severity",
            "high",
        ]);
        match cli_high.command {
            Some(Commands::Scan { min_severity, .. }) => {
                assert_eq!(min_severity, sashiko::db::SeverityFloor::High);
            }
            _ => panic!("expected scan command"),
        }
    }

    #[test]
    fn test_bugs_evaluate_security_cli_parses_overrides() {
        let args = [
            "sashiko",
            "bugs",
            "evaluate-security",
            "--all",
            "--re-evaluate",
            "--concurrency",
            "16",
            "--db",
            "/tmp/bugs.db",
            "--repo",
            "/tmp/linux",
            "-m",
            "gemini-3-flash-preview",
            "--effort",
            "high",
            "--format",
            "json",
        ];
        let cli = Cli::parse_from(args);
        let overrides = cli_overrides(&cli);
        assert_eq!(overrides.repository_path.as_deref(), Some("/tmp/linux"));
        assert_eq!(
            overrides.ai_model.as_deref(),
            Some("gemini-3-flash-preview")
        );
        assert_eq!(overrides.effort, Some(EffortMode::High));
        match cli.command {
            Some(Commands::Bugs {
                command:
                    BugsMainCommand::EvaluateSecurity {
                        bug,
                        all,
                        re_evaluate,
                        concurrency,
                        db,
                        format,
                        ..
                    },
            }) => {
                assert!(bug.is_none());
                assert!(all);
                assert!(re_evaluate);
                assert_eq!(concurrency, Some(16));
                assert_eq!(db.as_deref(), Some(Path::new("/tmp/bugs.db")));
                assert!(matches!(format, OutputFormat::Json));
            }
            _ => panic!("expected bugs evaluate-security command"),
        }
    }

    #[test]
    fn test_scan_exit_code_and_incomplete_report() {
        let mut summary = sashiko::scan::ScanSummary {
            target_sha: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            files_scanned: 2,
            chunks_total: 2,
            chunks_analyzed: 2,
            ..Default::default()
        };
        assert_eq!(scan_exit_code(&summary), 0);

        let mut clean_buf = termcolor::NoColor::new(Vec::new());
        write_scan_result(&mut clean_buf, &summary).unwrap();
        let clean_text = String::from_utf8(clean_buf.into_inner()).unwrap();
        assert!(clean_text.contains("No High or Critical defects found."));

        summary.min_severity = Some(sashiko::db::SeverityFloor::Medium);
        let mut med_buf = termcolor::NoColor::new(Vec::new());
        write_scan_result(&mut med_buf, &summary).unwrap();
        let med_text = String::from_utf8(med_buf.into_inner()).unwrap();
        assert!(med_text.contains("No Medium, High, or Critical defects found."));

        summary.min_severity = Some(sashiko::db::SeverityFloor::Low);
        let mut low_buf = termcolor::NoColor::new(Vec::new());
        write_scan_result(&mut low_buf, &summary).unwrap();
        let low_text = String::from_utf8(low_buf.into_inner()).unwrap();
        assert!(low_text.contains("No verified defects found."));

        summary.min_severity = Some(sashiko::db::SeverityFloor::Critical);
        let mut crit_buf = termcolor::NoColor::new(Vec::new());
        write_scan_result(&mut crit_buf, &summary).unwrap();
        let crit_text = String::from_utf8(crit_buf.into_inner()).unwrap();
        assert!(crit_text.contains("No Critical defects found."));
        summary.min_severity = None;

        // Partial chunk failure or candidate verification failure must exit 3
        // and never claim a clean scan.
        summary.chunks_analyzed = 1;
        summary.chunks_failed = 1;
        assert_eq!(scan_exit_code(&summary), 3);

        let mut chunk_fail_buf = termcolor::NoColor::new(Vec::new());
        write_scan_result(&mut chunk_fail_buf, &summary).unwrap();
        let chunk_fail_text = String::from_utf8(chunk_fail_buf.into_inner()).unwrap();
        assert!(chunk_fail_text.contains("Warning: scan incomplete"));
        assert!(!chunk_fail_text.contains("No High or Critical defects found."));

        summary.chunks_failed = 0;
        summary.candidates_failed = 1;
        assert_eq!(scan_exit_code(&summary), 3);

        let mut cand_fail_buf = termcolor::NoColor::new(Vec::new());
        write_scan_result(&mut cand_fail_buf, &summary).unwrap();
        let cand_fail_text = String::from_utf8(cand_fail_buf.into_inner()).unwrap();
        assert!(cand_fail_text.contains("1 candidate verification(s) failed"));
        assert!(!cand_fail_text.contains("No High or Critical defects found."));

        // Clean execution with a verified finding exits 1.
        summary.candidates_failed = 0;
        summary.findings.push(sashiko::scan::VerifiedScanBug {
            canonical_title: "smb: server: use-after-free in smb2_close()".to_string(),
            canonical_description: "Trigger / Preconditions: x\nFailure Mechanism: y\nImpact: z"
                .to_string(),
            severity: "High".to_string(),
            severity_explanation: "UAF".to_string(),
            subsystems: vec!["SMB3 SERVER (KSMBD)".to_string()],
            source_files: vec!["fs/smb/server/smb2pdu.c".to_string()],
            locations: serde_json::json!([]),
            introduced_in_commit: None,
            verified_on_sha: summary.target_sha.clone(),
            submitted_bugid: None,
            duplicate_of_bugid: None,
        });
        assert_eq!(scan_exit_code(&summary), 1);
    }

    #[test]
    fn test_format_cli_and_settings_errors_are_human_readable() {
        let str_err: Box<dyn std::error::Error> =
            "/home/user/.config/sashiko.toml already exists; use --force to overwrite it".into();
        let formatted = format_cli_error(str_err.as_ref());
        assert_eq!(
            formatted,
            "/home/user/.config/sashiko.toml already exists; use --force to overwrite it"
        );
        assert!(!formatted.starts_with('"'));

        let user_cfg = Settings::user_config_path();
        let unknown_field_err = config::ConfigError::Message(
            "unknown field `explicit_prompt_caching`, expected one of `max_tokens` for key `ai.gemini`"
                .to_string(),
        );
        let settings_msg = format_settings_load_error(&user_cfg, &unknown_field_err);
        assert!(settings_msg.contains(&user_cfg.display().to_string()));
        assert!(settings_msg.contains("sashiko init --force"));

        #[cfg(feature = "server")]
        {
            let daemon_msg = format_daemon_startup_error(
                &user_cfg,
                "[database] url must be set; a daemon has nowhere to store patchsets or reviews without one",
            );
            assert!(daemon_msg.contains(&user_cfg.display().to_string()));
            assert!(daemon_msg.contains("sashiko review"));
        }
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_nntp_ingest_filter_skips_non_project_traffic_on_shared_list() {
        let db = Database::new(&sashiko::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        })
        .await
        .unwrap();
        db.migrate().await.unwrap();
        db.ensure_mailing_list("linux-ext4", "org.kernel.vger.linux-ext4")
            .await
            .unwrap();

        let policy = sashiko::email_policy::EmailPolicyConfig::parse_content(
            r#"
            ["linux-ext4@vger.kernel.org"]
            reply_to = ["author", "list"]

            ["linux-ext4@vger.kernel.org".ingest_filter]
            allowed_subject_prefixes = ["e2fsprogs"]
            ignored_subject_prefixes = ["fstests", "xfstests"]
            allowed_paths = ["e2fsck/", "lib/ext2fs/"]
            ignored_paths = ["fs/", "tests/ext4/"]
            "#,
        )
        .unwrap();

        let review_settings = Settings::new().unwrap().review;

        let cover_body = concat!(
            "Cover letter\n\n",
            " fs/ext4/inode.c | 10 +++++-----\n",
            " 1 file changed, 5 insertions(+), 5 deletions(-)\n",
        );
        let kernel_diff = concat!(
            "diff --git a/fs/ext4/inode.c b/fs/ext4/inode.c\n",
            "--- a/fs/ext4/inode.c\n",
            "+++ b/fs/ext4/inode.c\n",
            "@@ -1 +1 @@\n-old\n+new\n",
        );
        let e2fs_diff = concat!(
            "diff --git a/e2fsck/pass1.c b/e2fsck/pass1.c\n",
            "--- a/e2fsck/pass1.c\n",
            "+++ b/e2fsck/pass1.c\n",
            "@@ -1 +1 @@\n-old\n+new\n",
        );

        let kernel_cover = ParsedArticle {
            group: "org.kernel.vger.linux-ext4".to_string(),
            article_id: "1".to_string(),
            source: MessageSource::Nntp,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: "kern-cover@example.com".to_string(),
                subject: "[PATCH 0/2] ext4: fix delayed alloc".to_string(),
                author: "Dev <dev@example.com>".to_string(),
                date: 1000,
                received_date: Some(1000),
                in_reply_to: None,
                references: vec![],
                index: 0,
                total: 2,
                to: "linux-ext4@vger.kernel.org".to_string(),
                cc: String::new(),
                is_patch_or_cover: true,
                version: None,
                body: cover_body.to_string(),
            }),
            patch: None,
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            submitter_email: None,
            receipt: None,
        };
        let kernel_patch = ParsedArticle {
            group: "org.kernel.vger.linux-ext4".to_string(),
            article_id: "2".to_string(),
            source: MessageSource::Nntp,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: "kern-p1@example.com".to_string(),
                subject: "[PATCH 1/2] ext4: fix inode".to_string(),
                author: "Dev <dev@example.com>".to_string(),
                date: 1001,
                received_date: Some(1001),
                in_reply_to: Some("kern-cover@example.com".to_string()),
                references: vec!["kern-cover@example.com".to_string()],
                index: 1,
                total: 2,
                to: "linux-ext4@vger.kernel.org".to_string(),
                cc: String::new(),
                is_patch_or_cover: true,
                version: None,
                body: "commit msg".to_string(),
            }),
            patch: Some(sashiko::patch::Patch {
                message_id: "kern-p1@example.com".to_string(),
                body: "commit msg".to_string(),
                diff: kernel_diff.to_string(),
                part_index: 1,
            }),
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            submitter_email: None,
            receipt: None,
        };
        let e2fs_patch = ParsedArticle {
            group: "org.kernel.vger.linux-ext4".to_string(),
            article_id: "3".to_string(),
            source: MessageSource::Nntp,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: "e2fs-p1@example.com".to_string(),
                subject: "[PATCH] e2fsck: fix extent check".to_string(),
                author: "Dev <dev@example.com>".to_string(),
                date: 1002,
                received_date: Some(1002),
                in_reply_to: None,
                references: vec![],
                index: 1,
                total: 1,
                to: "linux-ext4@vger.kernel.org".to_string(),
                cc: String::new(),
                is_patch_or_cover: true,
                version: None,
                body: "commit msg".to_string(),
            }),
            patch: Some(sashiko::patch::Patch {
                message_id: "e2fs-p1@example.com".to_string(),
                body: "commit msg".to_string(),
                diff: e2fs_diff.to_string(),
                part_index: 1,
            }),
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            submitter_email: None,
            receipt: None,
        };

        for article in [kernel_cover, kernel_patch, e2fs_patch] {
            let status = process_parsed_article(
                &db,
                article,
                None,
                &policy,
                &[],
                &review_settings,
                &sashiko::settings::AclSettings::default(),
            )
            .await;
            assert_eq!(status, ProcessStatus::Ingested);
        }

        let pending = db.get_pending_patchsets(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].subject.as_deref(),
            Some("[PATCH] e2fsck: fix extent check")
        );
        let skipped = db
            .get_patchset_summary_by_msgid("kern-cover@example.com", None, None)
            .await
            .unwrap();
        assert!(skipped.is_none());
        let stored_msg = db
            .get_message_id_by_msg_id("kern-cover@example.com")
            .await
            .unwrap();
        assert!(
            stored_msg.is_some(),
            "filtered NNTP messages remain stored in messages for thread continuity"
        );

        // MessageSource::GitArchive (--download bootstrap) must honor the same ingest_filter.
        let archive_kernel = ParsedArticle {
            group: "org.kernel.vger.linux-ext4".to_string(),
            article_id: "0123456789abcdef0123456789abcdef01234567".to_string(),
            source: MessageSource::GitArchive,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: "arch-kern@example.com".to_string(),
                subject: "[PATCH] ext4: archive filtered".to_string(),
                author: "Dev <dev@example.com>".to_string(),
                date: 1005,
                received_date: Some(1005),
                in_reply_to: None,
                references: vec![],
                index: 1,
                total: 1,
                to: "linux-ext4@vger.kernel.org".to_string(),
                cc: String::new(),
                is_patch_or_cover: true,
                version: None,
                body: "commit msg".to_string(),
            }),
            patch: Some(sashiko::patch::Patch {
                message_id: "arch-kern@example.com".to_string(),
                body: "commit msg".to_string(),
                diff: kernel_diff.to_string(),
                part_index: 1,
            }),
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: None,
            mr_title: None,
            mr_number: None,
            submitter_email: None,
            receipt: None,
        };
        assert_eq!(
            process_parsed_article(
                &db,
                archive_kernel,
                None,
                &policy,
                &[],
                &review_settings,
                &sashiko::settings::AclSettings::default(),
            )
            .await,
            ProcessStatus::Ingested
        );
        assert!(
            db.get_patchset_summary_by_msgid("arch-kern@example.com", None, None)
                .await
                .unwrap()
                .is_none(),
            "filtered GitArchive patch must not create a patchset"
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_raw_mbox_submission_persists_submitter_email() {
        let db = sashiko::db::Database::new(&sashiko::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        })
        .await
        .unwrap();
        db.migrate().await.unwrap();

        let raw = "\
From author@example.org Mon Jan 01 00:00:00 2026
Message-ID: <submitter-test-1@example.org>
From: Author <author@example.org>
Subject: [PATCH] mm: test submitter_email plumbing
Date: Mon, 01 Jan 2026 00:00:00 +0000

Body text.

---
 mm/test.c | 1 +
 1 file changed, 1 insertion(+)

diff --git a/mm/test.c b/mm/test.c
--- a/mm/test.c
+++ b/mm/test.c
@@ -1 +1,2 @@
 int a;
+int b;
";
        let submission = RawMboxSubmission {
            raw: raw.to_string(),
            submission_id: "inject-submitter-test".to_string(),
            source: MessageSource::ApiInject,
            group: "api-submit".to_string(),
            baseline: None,
            skip_subjects: None,
            only_subjects: None,
            submitted_at: Some(1_700_000_100),
            submitter_email: Some("Caller <Caller+ci@Example.COM>".to_string()),
        };
        let articles = submission.into_articles().expect("parsed articles");
        assert_eq!(articles.len(), 1);
        assert_eq!(
            articles[0].submitter_email.as_deref(),
            Some("Caller <Caller+ci@Example.COM>")
        );

        let policy = sashiko::email_policy::EmailPolicyConfig::default();
        let review_settings = sashiko::settings::Settings::new().unwrap().review;
        let status = process_parsed_article(
            &db,
            articles.into_iter().next().unwrap(),
            None,
            &policy,
            &[],
            &review_settings,
            &sashiko::settings::AclSettings::default(),
        )
        .await;
        assert_eq!(status, ProcessStatus::Ingested);

        let pending = db.get_pending_patchsets(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            db.get_patchset_submitter_email(pending[0].id)
                .await
                .unwrap()
                .as_deref(),
            Some("caller@example.com")
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_respin_pacing_ingest_scope_and_out_of_order_patch1() {
        let db = sashiko::db::Database::new(&sashiko::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        })
        .await
        .unwrap();
        db.migrate().await.unwrap();

        let policy = sashiko::email_policy::EmailPolicyConfig::default();
        let review_settings = sashiko::settings::Settings::new().unwrap().review;
        let acl = sashiko::settings::AclSettings::default();
        let now = chrono::Utc::now().timestamp();
        let author = "Contributor <contrib@example.org>".to_string();

        let make_article = |source: MessageSource,
                            msg_id: &str,
                            subject: &str,
                            index: u32,
                            total: u32,
                            body: &str,
                            diff: &str,
                            ts: i64,
                            in_reply_to: Option<&str>,
                            mr_url: Option<&str>,
                            mr_number: Option<i64>| ParsedArticle {
            group: if source == MessageSource::GitFetch {
                "git-fetch".to_string()
            } else if source == MessageSource::ApiInject {
                "api-submit".to_string()
            } else {
                "org.kvack.linux-mm".to_string()
            },
            article_id: msg_id.to_string(),
            source,
            metadata: Some(sashiko::patch::PatchsetMetadata {
                message_id: msg_id.to_string(),
                subject: subject.to_string(),
                author: author.clone(),
                date: ts,
                received_date: Some(ts),
                in_reply_to: in_reply_to.map(str::to_string),
                references: in_reply_to.into_iter().map(str::to_string).collect(),
                index,
                total,
                to: "linux-mm@kvack.org".to_string(),
                cc: String::new(),
                is_patch_or_cover: true,
                version: None,
                body: body.to_string(),
            }),
            patch: (index > 0).then(|| sashiko::patch::Patch {
                message_id: msg_id.to_string(),
                body: body.to_string(),
                diff: diff.to_string(),
                part_index: index,
            }),
            baseline: None,
            failed_error: None,
            skip_filters: None,
            only_filters: None,
            mr_url: mr_url.map(str::to_string),
            mr_title: mr_number.map(|_| "PR title".to_string()),
            mr_number,
            submitter_email: None,
            receipt: None,
        };

        // NNTP v1 is unpaced.
        let v1_msg = "ingest-v1@example.org";
        let a_v1 = make_article(
            MessageSource::Nntp,
            v1_msg,
            "[PATCH] mm: fast respin",
            1,
            1,
            "v1 body",
            "diff --git a/a b/a\n-1\n+2\n",
            now - 600,
            None,
            None,
            None,
        );
        assert_eq!(
            process_parsed_article(&db, a_v1, None, &policy, &[], &review_settings, &acl).await,
            ProcessStatus::Ingested
        );
        let v1_id = db.find_patchset_id_by_msgid(v1_msg).await.unwrap().unwrap();
        assert_eq!(db.get_patchset_embargo_until(v1_id).await.unwrap(), None);

        // NNTP v2 (2-part series) where cover letter arrives first and patch 1 arrives last
        // carrying the previous-version link inside its diff (with empty message body).
        let v2_cov = make_article(
            MessageSource::Nntp,
            "ingest-v2-0@example.org",
            "[PATCH v2 0/2] mm: renamed title",
            0,
            2,
            "cover",
            "",
            now - 20,
            None,
            None,
            None,
        );
        let v2_p2 = make_article(
            MessageSource::Nntp,
            "ingest-v2-2@example.org",
            "[PATCH v2 2/2] mm: part two",
            2,
            2,
            "p2",
            "diff --git a/b b/b\n-1\n+2\n",
            now - 10,
            Some("ingest-v2-0@example.org"),
            None,
            None,
        );
        let v2_p1 = make_article(
            MessageSource::Nntp,
            "ingest-v2-1@example.org",
            "[PATCH v2 1/2] mm: part one",
            1,
            2,
            "",
            "v1: https://lore.kernel.org/r/ingest-v1@example.org\ndiff --git a/a b/a\n-1\n+3\n",
            now,
            Some("ingest-v2-0@example.org"),
            None,
            None,
        );
        // Guard via SQLite trigger: v2 must never transition to Pending while
        // embargo_until is still NULL (even though patch 1 arrives last with
        // the previous-version link).
        db.execute(
            "CREATE TRIGGER assert_v2_not_pending_unpaced
             BEFORE UPDATE ON patchsets
             WHEN NEW.subject LIKE '%renamed title%'
              AND NEW.status = 'Pending'
              AND NEW.embargo_until IS NULL
             BEGIN
                 SELECT RAISE(ABORT, 'promoted to Pending before pacing');
             END",
            (),
        )
        .await
        .unwrap();
        for a in [v2_cov, v2_p2, v2_p1] {
            assert_eq!(
                process_parsed_article(&db, a, None, &policy, &[], &review_settings, &acl).await,
                ProcessStatus::Ingested
            );
        }
        db.execute("DROP TRIGGER assert_v2_not_pending_unpaced", ())
            .await
            .unwrap();
        let v2_id = db
            .find_patchset_id_by_msgid("ingest-v2-0@example.org")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_patchset_status(v2_id).await.unwrap().as_deref(),
            Some("Pending")
        );
        assert_eq!(
            db.get_previous_patchset_id_fresh(v2_id).await.unwrap(),
            Some(v1_id)
        );
        let v2_embargo = db.get_patchset_embargo_until(v2_id).await.unwrap();
        assert!(
            v2_embargo.is_some_and(|u| u >= now + 24 * 3600),
            "expected post-patch pacing embargo, got {v2_embargo:?}"
        );

        // ApiInject and forge PR sources are excluded from respin pacing.
        assert!(!is_respin_pacing_eligible(
            MessageSource::ApiInject,
            None,
            None
        ));
        assert!(!is_respin_pacing_eligible(
            MessageSource::ApiFetchThread,
            None,
            None
        ));
        assert!(!is_respin_pacing_eligible(
            MessageSource::GitFetch,
            Some("https://github.com/tytso/e2fsprogs/pull/99"),
            Some(99)
        ));
        assert!(!is_respin_pacing_eligible(
            MessageSource::Nntp,
            Some("https://github.com/tytso/e2fsprogs/pull/99"),
            None
        ));
        let api_v3 = make_article(
            MessageSource::ApiInject,
            "ingest-v3-api@example.org",
            "[PATCH v3] mm: fast respin",
            1,
            1,
            "api body",
            "diff --git a/a b/a\n-1\n+4\n",
            now + 5,
            None,
            None,
            None,
        );
        assert_eq!(
            process_parsed_article(&db, api_v3, None, &policy, &[], &review_settings, &acl).await,
            ProcessStatus::Ingested
        );
        let api_v3_id = db
            .find_patchset_id_by_msgid("ingest-v3-api@example.org")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_patchset_embargo_until(api_v3_id).await.unwrap(),
            None
        );

        // Transient DB error during pre-patch apply_respin_pacing_at (when
        // received_parts == 0) resets pre_patch_prev_id so post-patch retries
        // once the patch row is written (received_parts == 1).
        db.execute(
            "CREATE TRIGGER fail_pre_patch_pacing
             BEFORE UPDATE ON patchsets
             WHEN NEW.subject LIKE '%fast respin%'
              AND NEW.received_parts = 0
              AND NEW.embargo_until IS NOT NULL
             BEGIN
                 SELECT RAISE(ABORT, 'injected pre-patch pacing error');
             END",
            (),
        )
        .await
        .unwrap();
        let retry_v4 = make_article(
            MessageSource::Nntp,
            "ingest-v4-retry@example.org",
            "[PATCH v4] mm: fast respin",
            1,
            1,
            "v4 body",
            "diff --git a/a b/a\n-1\n+5\n",
            now + 10,
            None,
            None,
            None,
        );
        assert_eq!(
            process_parsed_article(&db, retry_v4, None, &policy, &[], &review_settings, &acl).await,
            ProcessStatus::Ingested
        );
        db.execute("DROP TRIGGER fail_pre_patch_pacing", ())
            .await
            .unwrap();
        let retry_v4_id = db
            .find_patchset_id_by_msgid("ingest-v4-retry@example.org")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_patchset_status(retry_v4_id)
                .await
                .unwrap()
                .as_deref(),
            Some("Pending")
        );
        assert!(
            db.get_patchset_embargo_until(retry_v4_id)
                .await
                .unwrap()
                .is_some(),
            "post-patch retry must apply pacing after pre-patch DB error"
        );

        // If post-patch pacing also fails, process_parsed_article returns Error
        // and leaves the patchset Incomplete rather than promoting it unpaced.
        db.execute(
            "CREATE TRIGGER fail_all_pacing_v5
             BEFORE UPDATE ON patchsets
             WHEN NEW.subject LIKE '%v5] mm: fast respin%'
              AND NEW.embargo_until IS NOT NULL
             BEGIN
                 SELECT RAISE(ABORT, 'injected persistent pacing error');
             END",
            (),
        )
        .await
        .unwrap();
        let fail_v5 = make_article(
            MessageSource::Nntp,
            "ingest-v5-fail@example.org",
            "[PATCH v5] mm: fast respin",
            1,
            1,
            "v5 body",
            "diff --git a/a b/a\n-1\n+6\n",
            now + 15,
            None,
            None,
            None,
        );
        assert_eq!(
            process_parsed_article(&db, fail_v5, None, &policy, &[], &review_settings, &acl).await,
            ProcessStatus::Error
        );
        db.execute("DROP TRIGGER fail_all_pacing_v5", ())
            .await
            .unwrap();
        let fail_v5_id = db
            .find_patchset_id_by_msgid("ingest-v5-fail@example.org")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_patchset_status(fail_v5_id).await.unwrap().as_deref(),
            Some("Incomplete")
        );

        // When pacing_hours > 0, a set_patchset_change_id_if_unset failure on a
        // part with part_index > 1 must return Error without promoting, and a
        // retry after the transient failure clears must link and pace.
        let cid = "20261229-mm-cid-retry-0001";
        let cid_v1 = make_article(
            MessageSource::Nntp,
            "ingest-cid-v1@example.org",
            "[PATCH] mm: original cid title",
            1,
            1,
            &format!("v1 body\n\nchange-id: {cid}\n"),
            "diff --git a/c b/c\n-1\n+2\n",
            now - 300,
            None,
            None,
            None,
        );
        assert_eq!(
            process_parsed_article(&db, cid_v1, None, &policy, &[], &review_settings, &acl).await,
            ProcessStatus::Ingested
        );
        let cid_v1_id = db
            .find_patchset_id_by_msgid("ingest-cid-v1@example.org")
            .await
            .unwrap()
            .unwrap();
        let cid_v2_p1 = make_article(
            MessageSource::Nntp,
            "ingest-cid-v2-1@example.org",
            "[PATCH v2 1/2] mm: renamed cid part one",
            1,
            2,
            "part one without change id",
            "diff --git a/c b/c\n-1\n+3\n",
            now + 20,
            None,
            None,
            None,
        );
        assert_eq!(
            process_parsed_article(&db, cid_v2_p1, None, &policy, &[], &review_settings, &acl)
                .await,
            ProcessStatus::Ingested
        );
        db.execute(
            &format!(
                "CREATE TRIGGER fail_cid_update
                 BEFORE UPDATE ON patchsets
                 WHEN NEW.change_id = '{cid}'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected change_id update error');
                 END"
            ),
            (),
        )
        .await
        .unwrap();
        let make_cid_v2_p2 = || {
            make_article(
                MessageSource::Nntp,
                "ingest-cid-v2-2@example.org",
                "[PATCH v2 2/2] mm: renamed cid part two",
                2,
                2,
                &format!("part two body\n\nchange-id: {cid}\n"),
                "diff --git a/d b/d\n-1\n+3\n",
                now + 21,
                Some("ingest-cid-v2-1@example.org"),
                None,
                None,
            )
        };
        assert_eq!(
            process_parsed_article(
                &db,
                make_cid_v2_p2(),
                None,
                &policy,
                &[],
                &review_settings,
                &acl
            )
            .await,
            ProcessStatus::Error
        );
        let cid_v2_id = db
            .find_patchset_id_by_msgid("ingest-cid-v2-1@example.org")
            .await
            .unwrap()
            .unwrap();
        let received_parts = |ps_id: i64| {
            let db = &db;
            async move {
                let mut r = db
                    .conn
                    .query(
                        "SELECT received_parts FROM patchsets WHERE id = ?",
                        libsql::params![ps_id],
                    )
                    .await
                    .unwrap();
                r.next().await.unwrap().unwrap().get::<i64>(0).unwrap()
            }
        };
        assert_eq!(received_parts(cid_v2_id).await, 1);
        assert_eq!(
            db.get_patchset_status(cid_v2_id).await.unwrap().as_deref(),
            Some("Incomplete")
        );
        assert_eq!(db.get_previous_patchset_id(cid_v2_id).await.unwrap(), None);
        assert_eq!(
            db.get_patchset_embargo_until(cid_v2_id).await.unwrap(),
            None
        );
        db.execute("DROP TRIGGER fail_cid_update", ())
            .await
            .unwrap();
        assert_eq!(
            process_parsed_article(
                &db,
                make_cid_v2_p2(),
                None,
                &policy,
                &[],
                &review_settings,
                &acl
            )
            .await,
            ProcessStatus::Ingested
        );
        assert_eq!(received_parts(cid_v2_id).await, 2);
        assert_eq!(
            db.get_previous_patchset_id(cid_v2_id).await.unwrap(),
            Some(cid_v1_id)
        );
        assert!(
            db.get_patchset_embargo_until(cid_v2_id)
                .await
                .unwrap()
                .is_some(),
            "retry after change_id failure must link and pace"
        );
        assert_eq!(
            db.get_patchset_status(cid_v2_id).await.unwrap().as_deref(),
            Some("Pending")
        );

        // Effective pacing_hours uses the patchset's stored subject and unioned
        // subsystems even when the completing patch's own headers resolve to 0.
        let mut union_policy = sashiko::email_policy::EmailPolicyConfig::default();
        union_policy.defaults.respin_pacing_hours = 0;
        union_policy.lists.insert(
            "netdev@vger.kernel.org".to_string(),
            sashiko::email_policy::MailingListPolicy {
                respin_pacing_hours: Some(24),
                subject_prefixes: vec!["net-next".to_string()],
                ..Default::default()
            },
        );
        union_policy.lists.insert(
            "bpf@vger.kernel.org".to_string(),
            sashiko::email_policy::MailingListPolicy {
                respin_pacing_hours: Some(0),
                ..Default::default()
            },
        );
        let with_to = |mut a: ParsedArticle, to: &str| {
            a.metadata.as_mut().unwrap().to = to.to_string();
            a
        };

        // Case A: cover letter targets netdev (24h); completing patch 1/2 (arriving
        // last with the v1 link) omits netdev so its own headers resolve to 0h.
        let ua_v1 = with_to(
            make_article(
                MessageSource::Nntp,
                "ua-v1@example.org",
                "[PATCH] net: union a",
                1,
                1,
                "v1",
                "diff --git a/ua b/ua\n-1\n+2\n",
                now - 400,
                None,
                None,
                None,
            ),
            "netdev@vger.kernel.org",
        );
        assert_eq!(
            process_parsed_article(&db, ua_v1, None, &union_policy, &[], &review_settings, &acl)
                .await,
            ProcessStatus::Ingested
        );
        for art in [
            with_to(
                make_article(
                    MessageSource::Nntp,
                    "ua-v2-0@example.org",
                    "[PATCH v2 0/2] net: renamed union a",
                    0,
                    2,
                    "cov",
                    "",
                    now - 10,
                    None,
                    None,
                    None,
                ),
                "netdev@vger.kernel.org",
            ),
            with_to(
                make_article(
                    MessageSource::Nntp,
                    "ua-v2-2@example.org",
                    "[PATCH v2 2/2] net: p2",
                    2,
                    2,
                    "p2",
                    "diff --git a/ua2 b/ua2\n-1\n+3\n",
                    now - 9,
                    Some("ua-v2-0@example.org"),
                    None,
                    None,
                ),
                "netdev@vger.kernel.org",
            ),
            with_to(
                make_article(
                    MessageSource::Nntp,
                    "ua-v2-1@example.org",
                    "[PATCH v2 1/2] net: p1",
                    1,
                    2,
                    "v1: https://lore.kernel.org/r/ua-v1@example.org\n",
                    "diff --git a/ua b/ua\n-1\n+3\n",
                    now - 8,
                    Some("ua-v2-0@example.org"),
                    None,
                    None,
                ),
                "unlisted@example.org",
            ),
        ] {
            assert_eq!(
                process_parsed_article(&db, art, None, &union_policy, &[], &review_settings, &acl)
                    .await,
                ProcessStatus::Ingested
            );
        }
        let ua_v2_id = db
            .find_patchset_id_by_msgid("ua-v2-0@example.org")
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.get_patchset_embargo_until(ua_v2_id)
                .await
                .unwrap()
                .is_some(),
            "completing patch omitting paced list must still pace via stored cover subsystems"
        );
        assert_eq!(
            db.get_patchset_status(ua_v2_id).await.unwrap().as_deref(),
            Some("Pending")
        );

        // Case B: cover letter carries [net-next] targeting netdev+bpf; completing
        // patch 2/2 drops [net-next] and addresses only bpf (0h).
        let ub_v1 = with_to(
            make_article(
                MessageSource::Nntp,
                "ub-v1@example.org",
                "[PATCH net-next] net: union b",
                1,
                1,
                "v1",
                "diff --git a/ub b/ub\n-1\n+2\n",
                now - 400,
                None,
                None,
                None,
            ),
            "netdev@vger.kernel.org, bpf@vger.kernel.org",
        );
        assert_eq!(
            process_parsed_article(&db, ub_v1, None, &union_policy, &[], &review_settings, &acl)
                .await,
            ProcessStatus::Ingested
        );
        for art in [
            with_to(
                make_article(
                    MessageSource::Nntp,
                    "ub-v2-0@example.org",
                    "[PATCH net-next v2 0/2] net: renamed union b",
                    0,
                    2,
                    "cov",
                    "",
                    now - 10,
                    None,
                    None,
                    None,
                ),
                "netdev@vger.kernel.org, bpf@vger.kernel.org",
            ),
            with_to(
                make_article(
                    MessageSource::Nntp,
                    "ub-v2-2@example.org",
                    "[PATCH v2 2/2] net: p2",
                    2,
                    2,
                    "p2",
                    "diff --git a/ub2 b/ub2\n-1\n+3\n",
                    now - 9,
                    Some("ub-v2-0@example.org"),
                    None,
                    None,
                ),
                "bpf@vger.kernel.org",
            ),
            with_to(
                make_article(
                    MessageSource::Nntp,
                    "ub-v2-1@example.org",
                    "[PATCH v2 1/2] net: p1",
                    1,
                    2,
                    "v1: https://lore.kernel.org/r/ub-v1@example.org\n",
                    "diff --git a/ub b/ub\n-1\n+3\n",
                    now - 8,
                    Some("ub-v2-0@example.org"),
                    None,
                    None,
                ),
                "bpf@vger.kernel.org",
            ),
        ] {
            assert_eq!(
                process_parsed_article(&db, art, None, &union_policy, &[], &review_settings, &acl)
                    .await,
                ProcessStatus::Ingested
            );
        }
        let ub_v2_id = db
            .find_patchset_id_by_msgid("ub-v2-0@example.org")
            .await
            .unwrap()
            .unwrap();
        assert!(
            db.get_patchset_embargo_until(ub_v2_id)
                .await
                .unwrap()
                .is_some(),
            "completing patch dropping subject_prefixes on 0h cross-posted list must still pace"
        );
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn test_recover_interrupted_patchsets_pacing_and_auto_review() {
        let db_settings = sashiko::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Database::new(&db_settings).await.unwrap();
        db.migrate().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let author = "Dev <dev@example.org>";
        let acl = sashiko::settings::AclSettings::default();
        let mut policy = sashiko::email_policy::EmailPolicyConfig::default();
        policy.defaults.respin_pacing_hours = 24;
        policy.lists.insert(
            "fast@vger.kernel.org".to_string(),
            sashiko::email_policy::MailingListPolicy {
                respin_pacing_hours: Some(0),
                ..Default::default()
            },
        );
        let mapping = vec![
            sashiko::settings::SubsystemMapping {
                pattern: r"linux-mm@kvack\.org".to_string(),
                name: "mm".to_string(),
            },
            sashiko::settings::SubsystemMapping {
                pattern: r"fast@vger\.kernel\.org".to_string(),
                name: "fast".to_string(),
            },
        ];
        let deferred = db.with_deferred_completion(true);

        // Helper to seed a complete stranded Incomplete patchset.
        let seed_stranded = |mid: &'static str,
                             subj: &'static str,
                             to: &'static str,
                             list: &'static str,
                             ver: u32,
                             ts: i64| {
            let db = &db;
            let deferred = &deferred;
            async move {
                let tid = db.create_thread(mid, subj, ts).await.unwrap();
                db.create_message_with_references(
                    mid,
                    tid,
                    None,
                    author,
                    subj,
                    ts,
                    "body",
                    to,
                    "",
                    None,
                    Some(list),
                    None,
                )
                .await
                .unwrap();
                let ps = deferred
                    .create_patchset(
                        tid,
                        Some(mid),
                        mid,
                        subj,
                        author,
                        ts,
                        1,
                        3,
                        to,
                        "",
                        Some(ver),
                        1,
                        None,
                        true,
                        None,
                        None,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                deferred
                    .create_patch_with_git_patch_id(ps, mid, 1, "diff\n", None)
                    .await
                    .unwrap();
                ps
            }
        };

        // 1. auto_review = false promotes stranded row to Awaiting Review (not Pending).
        let ar_ps = seed_stranded(
            "rec-ar@example.org",
            "[PATCH] mm: auto review off",
            "linux-mm@kvack.org",
            "org.kernel.vger.linux-mm",
            1,
            now - 10,
        )
        .await;
        recover_interrupted_patchsets(&db.with_auto_review(false), &policy, &mapping, &acl, None)
            .await;
        assert_eq!(
            db.get_patchset_status(ar_ps).await.unwrap().as_deref(),
            Some("Awaiting Review")
        );

        // 2. auto_review = true: stranded NNTP v2 (with NULL previous_patchset_id
        // simulating crash before lineage/pacing) is reconciled, paced, and promoted.
        let _v1 = seed_stranded(
            "rec-v1@example.org",
            "[PATCH] mm: stranded respin",
            "linux-mm@kvack.org",
            "org.kernel.vger.linux-mm",
            1,
            now - 600,
        )
        .await;
        db.finalize_patchset_completion(_v1).await.unwrap();
        let v2 = seed_stranded(
            "rec-v2@example.org",
            "[PATCH v2] mm: stranded respin",
            "linux-mm@kvack.org",
            "org.kernel.vger.linux-mm",
            2,
            now - 20,
        )
        .await;
        db.execute(
            "UPDATE patchsets SET previous_patchset_id = NULL, embargo_until = NULL WHERE id = ?",
            libsql::params![v2],
        )
        .await
        .unwrap();

        // 3. Stranded api-submit respin is promoted without pacing.
        let api_v1 = seed_stranded(
            "rec-api-v1@example.org",
            "[PATCH] mm: stranded api",
            "linux-mm@kvack.org",
            "api-submit",
            1,
            now - 600,
        )
        .await;
        db.finalize_patchset_completion(api_v1).await.unwrap();
        let api_ps = seed_stranded(
            "rec-api-v2@example.org",
            "[PATCH v2] mm: stranded api",
            "linux-mm@kvack.org",
            "api-submit",
            2,
            now - 15,
        )
        .await;

        // 4. Stranded NNTP respin on a list with respin_pacing_hours = 0 is not paced.
        let _f1 = seed_stranded(
            "rec-fast-v1@example.org",
            "[PATCH] fast: zero pacing",
            "fast@vger.kernel.org",
            "org.kernel.vger.fast",
            1,
            now - 600,
        )
        .await;
        db.finalize_patchset_completion(_f1).await.unwrap();
        let f2 = seed_stranded(
            "rec-fast-v2@example.org",
            "[PATCH v2] fast: zero pacing",
            "fast@vger.kernel.org",
            "org.kernel.vger.fast",
            2,
            now - 10,
        )
        .await;

        // 5. Stranded NNTP respin whose startup pacing errors stays Incomplete.
        let err_v1 = seed_stranded(
            "rec-err-v1@example.org",
            "[PATCH] mm: stranded err",
            "linux-mm@kvack.org",
            "org.kernel.vger.linux-mm",
            1,
            now - 600,
        )
        .await;
        db.finalize_patchset_completion(err_v1).await.unwrap();
        let err_ps = seed_stranded(
            "rec-err-v2@example.org",
            "[PATCH v2] mm: stranded err",
            "linux-mm@kvack.org",
            "org.kernel.vger.linux-mm",
            2,
            now - 5,
        )
        .await;
        db.execute(
            "CREATE TRIGGER fail_startup_pacing_v4
             BEFORE UPDATE ON patchsets
             WHEN NEW.subject LIKE '%mm: stranded err%'
              AND NEW.embargo_until IS NOT NULL
             BEGIN
                 SELECT RAISE(ABORT, 'injected startup pacing error');
             END",
            (),
        )
        .await
        .unwrap();

        recover_interrupted_patchsets(&db.with_auto_review(true), &policy, &mapping, &acl, None)
            .await;
        db.execute("DROP TRIGGER fail_startup_pacing_v4", ())
            .await
            .unwrap();

        assert_eq!(
            db.get_patchset_status(v2).await.unwrap().as_deref(),
            Some("Pending")
        );
        assert!(db.get_patchset_embargo_until(v2).await.unwrap().is_some());
        assert_eq!(
            db.get_patchset_status(api_ps).await.unwrap().as_deref(),
            Some("Pending")
        );
        assert_eq!(db.get_patchset_embargo_until(api_ps).await.unwrap(), None);
        assert_eq!(
            db.get_patchset_status(f2).await.unwrap().as_deref(),
            Some("Pending")
        );
        assert_eq!(db.get_patchset_embargo_until(f2).await.unwrap(), None);
        assert_eq!(
            db.get_patchset_status(err_ps).await.unwrap().as_deref(),
            Some("Incomplete")
        );

        // 6. Stranded complete v1 on a list with static embargo_hours = 24 keeps
        // its static embargo after recovery; a DB write error skips promotion.
        policy.lists.insert(
            "embargoed@vger.kernel.org".to_string(),
            sashiko::email_policy::MailingListPolicy {
                embargo_hours: Some(24),
                respin_pacing_hours: Some(0),
                ..Default::default()
            },
        );
        let mut mapping_with_emb = mapping.clone();
        mapping_with_emb.push(sashiko::settings::SubsystemMapping {
            pattern: r"embargoed@vger\.kernel\.org".to_string(),
            name: "embargoed".to_string(),
        });
        let emb_ok = seed_stranded(
            "rec-emb-ok@example.org",
            "[PATCH] emb: static ok",
            "embargoed@vger.kernel.org",
            "org.kernel.vger.embargoed",
            1,
            now - 60,
        )
        .await;
        let emb_err = seed_stranded(
            "rec-emb-err@example.org",
            "[PATCH] emb: static err",
            "embargoed@vger.kernel.org",
            "org.kernel.vger.embargoed",
            1,
            now - 50,
        )
        .await;
        db.execute(
            "CREATE TRIGGER fail_startup_static_embargo
             BEFORE UPDATE ON patchsets
             WHEN NEW.subject = '[PATCH] emb: static err'
              AND NEW.embargo_until IS NOT NULL
             BEGIN
                 SELECT RAISE(ABORT, 'injected static embargo error');
             END",
            (),
        )
        .await
        .unwrap();
        recover_interrupted_patchsets(
            &db.with_auto_review(true),
            &policy,
            &mapping_with_emb,
            &acl,
            None,
        )
        .await;
        db.execute("DROP TRIGGER fail_startup_static_embargo", ())
            .await
            .unwrap();
        assert_eq!(
            db.get_patchset_status(emb_ok).await.unwrap().as_deref(),
            Some("Pending")
        );
        assert_eq!(
            db.get_patchset_embargo_until(emb_ok).await.unwrap(),
            Some((now - 60) + 24 * 3600)
        );
        assert_eq!(
            db.get_patchset_status(emb_err).await.unwrap().as_deref(),
            Some("Incomplete")
        );
    }
}
