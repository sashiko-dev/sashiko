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

use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use reqwest::Client;
use sashiko::api::{PatchsetsResponse, SubmitRequest, SubmitResponse};
use sashiko::auth::LocalToken;
use sashiko::patch::parse_email;
use sashiko::project::ReviewProfile;
use sashiko::settings::Settings;
use sashiko::utils::utf8_prefix;
use serde_json::{Value, from_str};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::OnceLock;
use termcolor::{Color, ColorChoice, ColorSpec, StandardStream, WriteColor};

static COLOR_CHOICE: OnceLock<ColorChoice> = OnceLock::new();

/// The project this invocation is for, resolved once in `main`.
///
/// Held the way `COLOR_CHOICE` is, for the same reason: it comes from a global
/// flag and is read far from where it is parsed, and threading it through every
/// intervening signature would say nothing the flag does not already say.
static PROJECT: OnceLock<ReviewProfile> = OnceLock::new();

/// The resolved project. Defaults rather than panicking, because a command that
/// never touches a project should not depend on `main` having set it.
fn project() -> ReviewProfile {
    PROJECT.get().copied().unwrap_or_default()
}

#[derive(Parser)]
#[command(name = "sashiko-cli")]
#[command(about = "CLI tool for interacting with Sashiko", long_about = None)]
#[command(version = env!("SASHIKO_VERSION_STRING"))]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Override server URL (default: from settings or http://127.0.0.1:8080)
    #[arg(long, alias = "url", global = true, env = "SASHIKO_SERVER")]
    server: Option<String>,

    /// Output format (text, json)
    #[arg(long, global = true, default_value = "text")]
    format: OutputFormat,

    /// When to use color: auto (default), always, never
    #[arg(long, global = true, default_value = "auto")]
    color: ColorMode,

    /// The codebase to review (default: the configured project, else linux)
    #[arg(long, global = true, env = "SASHIKO_PROJECT")]
    project: Option<ReviewProfile>,

    /// Bearer token for authenticating API requests
    #[arg(long, global = true, env = "SASHIKO_API_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

#[derive(Clone, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Clone, ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

struct ShowOptions {
    patch: Option<i64>,
    summary: bool,
    issues: bool,
    since: Option<i64>,
    inline: bool,
    diff: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Submit a patch or range for review
    Submit {
        /// Revision range, commit SHA, or path to mbox file.
        /// Defaults to "HEAD" if in a git repo, or reads from stdin if piped.
        #[arg(value_name = "INPUT")]
        input: Option<String>,

        /// Explicitly set type (overrides auto-detection)
        #[arg(long, value_enum)]
        r#type: Option<SubmitType>,

        /// Override repository path (defaults to settings)
        #[arg(long, short = 'r')]
        repo: Option<PathBuf>,

        /// Baseline commit (for mbox injection only)
        #[arg(long)]
        baseline: Option<String>,

        /// Skip review for patches matching subject pattern (with wildcards, e.g. mm:*)
        #[arg(long, value_name = "PATTERN")]
        skip_subject: Option<Vec<String>>,

        /// Only review patches matching subject pattern (with wildcards, e.g. *PRODKERNEL*)
        #[arg(long, value_name = "PATTERN")]
        only_subject: Option<Vec<String>>,
    },
    /// Show server status and statistics
    Status,
    /// List patchsets or reviews
    List {
        /// Filter query (e.g. "pending", "failed", "linux-mm")
        #[arg(value_name = "FILTER")]
        filter: Option<String>,

        /// Page number
        #[arg(long, default_value_t = 1)]
        page: usize,

        /// Items per page
        #[arg(long, default_value_t = 20)]
        per_page: usize,
    },
    /// Show details of a patchset or review
    Show {
        /// ID of the patchset or "latest"
        #[arg(default_value = "latest")]
        id: String,

        /// Stream status updates linearly
        #[arg(long, short = 'w')]
        watch: bool,

        /// Show only a single patch by part index (1-indexed)
        #[arg(long, conflicts_with = "issues")]
        patch: Option<i64>,

        /// Show compact progress summary
        #[arg(long, short = 's')]
        summary: bool,

        /// Show only patches with issues found
        #[arg(long, short = 'i', conflicts_with = "patch")]
        issues: bool,

        /// Show only reviews newer than this review ID
        #[arg(long)]
        since: Option<i64>,

        /// Include inline review content in text output
        #[arg(long)]
        inline: bool,

        /// Compare with another patchset ID
        #[arg(long, short = 'd')]
        diff: Option<String>,
    },
    /// Request a re-review of a completed patchset
    Rerun {
        /// ID of the patchset to re-review
        id: i64,
    },
    /// Cancel a pending review
    Cancel {
        /// ID of the patchset to cancel
        id: i64,

        /// Force cancel even if the review is already in progress
        #[arg(long, short)]
        force: bool,
    },
    /// Run a local review (or queue to running server)
    Local {
        /// Git revision, range (e.g. HEAD~3..HEAD), or commit SHA
        #[arg(default_value = "HEAD")]
        input: String,

        /// Baseline reference (default: parent of first commit in range)
        #[arg(long)]
        baseline: Option<String>,

        /// Path to git repository (default: current directory)
        #[arg(long, short = 'r')]
        repo: Option<PathBuf>,

        /// Skip AI review, only test patch application
        #[arg(long)]
        no_ai: bool,

        /// Custom prompt to append to the review task
        #[arg(long)]
        custom_prompt: Option<String>,

        /// Force local execution even if server is running
        #[arg(long)]
        force_local: bool,

        /// Pause on failure, wait for agent/user to fix code, and re-run automatically
        #[arg(long)]
        interactive: bool,

        /// Output concise machine-friendly JSON for AI agents and skip plain-text report generation
        #[arg(long)]
        agent: bool,
    },
    /// Query and triage bugs in the Sashiko bug repository
    Bugs {
        #[command(subcommand)]
        action: BugCommands,
    },
    /// Mint stateless API tokens for AI agents and automation
    Token {
        #[command(subcommand)]
        action: TokenCommands,
    },
}

#[derive(Subcommand)]
enum BugCommands {
    /// List bugs matching filters
    List {
        /// Filter by subsystem title
        #[arg(long)]
        subsystem: Option<String>,

        /// Filter by minimum severity (low, medium, high, critical)
        #[arg(long)]
        severity: Option<String>,

        /// Filter by minimum CVSS v4.0 security score (0.0 to 10.0)
        #[arg(long)]
        min_security_score: Option<String>,

        /// Filter by security classification (vulnerability, hardening, not_security; comma-separated)
        #[arg(long)]
        security_class: Option<String>,

        /// Filter by lifecycle status (new, open, fixed, closed, dismissed, duplicate)
        #[arg(long)]
        status: Option<String>,

        /// Full-text search query
        #[arg(long, short = 'q')]
        query: Option<String>,

        /// Sort field (severity, security_score, created_at, discoveries, status, assignee, problem)
        #[arg(long)]
        sort_by: Option<String>,

        /// Sort direction (asc, desc)
        #[arg(long)]
        sort_order: Option<String>,

        /// Page number
        #[arg(long, default_value_t = 1)]
        page: usize,

        /// Items per page
        #[arg(long, default_value_t = 20)]
        per_page: usize,
    },
    /// Show full details of a bug by bugid or ID
    Show {
        /// Bug identifier (<project>-<uuid> or numeric ID)
        id: String,
    },
    /// Perform a triage action or add a comment on a bug
    Action {
        /// Bug identifier (<project>-<uuid> or numeric ID)
        id: String,

        /// Action to perform (comment, close, dismiss, assign, mark_duplicate, evaluate_security)
        #[arg(long)]
        action: String,

        /// Comment text to attach
        #[arg(long)]
        comment: Option<String>,

        /// Path to file containing comment/reproducer/patch body (use `-` for stdin)
        #[arg(long, conflicts_with = "comment")]
        comment_file: Option<String>,

        /// Comment type for `comment` action (comment, proposed_fix, reproducer)
        #[arg(long)]
        kind: Option<String>,

        /// Assignee email (for assign action)
        #[arg(long)]
        assignee: Option<String>,

        /// Canonical bug identifier (<project>-<uuid> or numeric ID, for mark_duplicate action)
        #[arg(long)]
        duplicate_of: Option<String>,
    },
}

#[derive(Subcommand)]
enum TokenCommands {
    /// Mint a stateless API token
    Create {
        /// Target email address (operators only; defaults to caller's email)
        #[arg(long)]
        email: Option<String>,

        /// Maximum bug access level: read (default), comment, or manage
        #[arg(long, default_value = "read")]
        access: String,

        /// Token validity in days (1..=90)
        #[arg(long, default_value_t = 30)]
        days: u64,
    },
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
enum SubmitType {
    /// Submit a raw mbox file (or - for stdin)
    Mbox,
    /// Submit a single remote commit
    Remote,
    /// Submit a range of remote commits
    Range,
    /// Fetch a thread from lore.kernel.org by message ID
    Thread,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    COLOR_CHOICE
        .set(match cli.color {
            ColorMode::Always => ColorChoice::Always,
            ColorMode::Never => ColorChoice::Never,
            ColorMode::Auto => {
                if std::io::stdout().is_terminal() {
                    ColorChoice::Auto
                } else {
                    ColorChoice::Never
                }
            }
        })
        .unwrap();

    // Load settings, falling back to defaults if file missing/invalid
    let base_url = cli.server.unwrap_or_else(|| match Settings::new() {
        Ok(s) => {
            if s.server.host.contains(':') {
                format!("http://[::1]:{}", s.server.port)
            } else {
                format!("http://{}:{}", s.server.host, s.server.port)
            }
        }
        Err(e) => {
            if e.to_string().contains("not found") {
                "http://127.0.0.1:8080".to_string()
            } else {
                panic!("Failed to parse Settings.toml: {}", e);
            }
        }
    });

    // Same precedence as the server: the flag, then what the settings file
    // says it is for, then the default. A missing or unreadable settings file
    // is not fatal here, since most commands only talk to a running server.
    let configured_project = Settings::new().ok().and_then(|s| s.project.kind);
    PROJECT
        .set(
            cli.project
                .or(configured_project.map(ReviewProfile::from))
                .unwrap_or_default(),
        )
        .expect("project is set exactly once, here");

    let client = build_client(cli.token.as_deref())?;

    if let Err(e) = run_command(cli.command, &client, &base_url, cli.format).await {
        print_colored(Color::Red, "Error: ");
        println!("{}", e);

        // Provide helpful hints for common errors
        if let Some(req_err) = e.downcast_ref::<reqwest::Error>() {
            if req_err.is_connect() {
                println!("\nHint: Is the Sashiko server running at {}?", base_url);
                println!("      You can start it with `cargo run --bin sashiko`");
            } else if let Some(status) = req_err.status() {
                if status == reqwest::StatusCode::NOT_FOUND {
                    println!("\nHint: The requested resource was not found.");
                } else if status == reqwest::StatusCode::BAD_REQUEST {
                    println!("\nHint: The request was invalid. Check your arguments.");
                }
            }
        }
        std::process::exit(1);
    }

    Ok(())
}

/// Builds the HTTP client, presenting an explicit bearer token if supplied or
/// the local server's token when one is readable.
///
/// When `explicit_token` is `Some(...)`, the local operator token file is
/// never consulted: passing `--token ""` intentionally sheds privileges and
/// builds an unauthenticated client, and invalid header characters fail fast.
fn build_client(explicit_token: Option<&str>) -> Result<Client> {
    let bearer = match explicit_token {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(Client::new());
            }
            Some(trimmed.to_owned())
        }
        None => Settings::new()
            .ok()
            .and_then(|settings| LocalToken::read_from(&settings.local_token_path()).ok())
            .map(|t| t.secret().to_owned()),
    };

    let Some(secret) = bearer else {
        return Ok(Client::new());
    };

    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", secret))
        .context("Invalid bearer token: contains non-ASCII or control characters")?;
    value.set_sensitive(true);

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::AUTHORIZATION, value);

    Client::builder()
        .default_headers(headers)
        .build()
        .context("Failed to construct HTTP client")
}

async fn check_response(resp: reqwest::Response) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let detail = body.trim();
    if detail.is_empty() {
        anyhow::bail!("HTTP {}", status);
    } else {
        anyhow::bail!("HTTP {}: {}", status, detail);
    }
}

async fn run_command(
    command: Commands,
    client: &Client,
    base_url: &str,
    format: OutputFormat,
) -> Result<()> {
    match command {
        Commands::Submit {
            input,
            r#type,
            repo,
            baseline,
            skip_subject,
            only_subject,
        } => {
            handle_submit(
                client,
                base_url,
                input,
                r#type,
                repo,
                baseline,
                skip_subject,
                only_subject,
                format,
            )
            .await
        }
        Commands::Status => handle_status(client, base_url, format).await,
        Commands::List {
            filter,
            page,
            per_page,
        } => handle_list(client, base_url, page, per_page, filter, format).await,
        Commands::Show {
            id,
            watch,
            patch,
            summary,
            issues,
            since,
            inline,
            diff,
        } => {
            let opts = ShowOptions {
                patch,
                summary,
                issues,
                since,
                inline,
                diff,
            };
            handle_show(client, base_url, id, watch, format, opts).await
        }
        Commands::Rerun { id } => handle_rerun(client, base_url, id, format).await,
        Commands::Cancel { id, force } => handle_cancel(client, base_url, id, force, format).await,
        Commands::Local {
            input,
            baseline,
            repo,
            no_ai,
            custom_prompt,
            force_local,
            interactive,
            agent,
        } => {
            handle_local(
                client,
                base_url,
                input,
                baseline,
                repo,
                no_ai,
                custom_prompt,
                force_local,
                interactive,
                agent,
                format,
            )
            .await
        }
        Commands::Bugs { action } => handle_bugs(client, base_url, action, format).await,
        Commands::Token { action } => handle_token(client, base_url, action, format).await,
    }
}

fn bug_query_param(id: &str) -> (&'static str, String) {
    let trimmed = id.trim();
    if trimmed.parse::<i64>().is_ok() {
        ("id", trimmed.to_string())
    } else {
        ("bugid", trimmed.to_string())
    }
}

fn format_bug_security_badge(bug: &Value) -> String {
    match bug["security_class"].as_str() {
        Some("vulnerability") => {
            let rating = bug["security_rating"].as_str().unwrap_or("Vuln");
            if let Some(score) = bug["security_score"].as_f64() {
                format!("{} {:.1}", rating, score)
            } else {
                rating.to_string()
            }
        }
        Some("hardening") => "Hardening".to_string(),
        Some("not_security") => "Not Security".to_string(),
        _ if bug["security_eval_requested"].as_bool() == Some(true) => "Queued".to_string(),
        _ => "-".to_string(),
    }
}

fn format_bug_security_detail(bug: &Value) -> Option<String> {
    let cls = bug["security_class"].as_str();
    let queued = bug["security_eval_requested"].as_bool() == Some(true);
    let summary = bug["security_summary"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut line = match cls {
        Some("vulnerability") => {
            let rating = bug["security_rating"].as_str().unwrap_or("Vulnerability");
            let score = bug["security_score"].as_f64().unwrap_or(0.0);
            match bug["cvss_vector"].as_str().filter(|s| !s.is_empty()) {
                Some(vec_str) => format!("{} ({:.1}/10.0, {})", rating, score, vec_str),
                None => format!("{} ({:.1}/10.0)", rating, score),
            }
        }
        Some("hardening") => "Hardening (0.0/10.0)".to_string(),
        Some("not_security") => "Not Security (0.0/10.0)".to_string(),
        _ if queued => return Some("Queued for evaluation".to_string()),
        _ => return None,
    };
    if queued {
        line.push_str(" [re-evaluation queued]");
    }
    if let Some(sum) = summary {
        line.push_str(" — ");
        line.push_str(sum);
    }
    Some(line)
}

async fn handle_bugs(
    client: &Client,
    base_url: &str,
    action: BugCommands,
    format: OutputFormat,
) -> Result<()> {
    match action {
        BugCommands::List {
            subsystem,
            severity,
            min_security_score,
            security_class,
            status,
            query,
            sort_by,
            sort_order,
            page,
            per_page,
        } => {
            let mut req = client.get(format!("{}/api/bugs", base_url)).query(&[
                ("page", page.to_string()),
                ("per_page", per_page.to_string()),
            ]);
            if let Some(sub) = subsystem {
                req = req.query(&[("subsystem", sub)]);
            }
            if let Some(sev) = severity {
                req = req.query(&[("min_severity", sev)]);
            }
            if let Some(min_sec) = min_security_score {
                req = req.query(&[("min_security_score", min_sec)]);
            }
            if let Some(sec_cls) = security_class {
                req = req.query(&[("security_class", sec_cls)]);
            }
            if let Some(st) = status {
                req = req.query(&[("lifecycle_status", st)]);
            }
            if let Some(q) = query {
                req = req.query(&[("q", q)]);
            }
            if let Some(sb) = sort_by {
                req = req.query(&[("sort_by", sb)]);
            }
            if let Some(so) = sort_order {
                req = req.query(&[("sort_order", so)]);
            }
            let resp = check_response(req.send().await?).await?;
            let body: Value = resp.json().await?;
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&body)?);
                }
                OutputFormat::Text => {
                    let bugs = body
                        .get("items")
                        .or_else(|| body.get("bugs"))
                        .and_then(|v| v.as_array())
                        .ok_or_else(|| anyhow::anyhow!("API response missing 'items' array"))?;
                    let total = body["total"].as_u64().unwrap_or(bugs.len() as u64);
                    println!("Bugs ({} total):", total);
                    for bug in bugs {
                        let label = bug["slug"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| bug["bugid"].as_str().filter(|s| !s.is_empty()))
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                let id = bug["internal_id"]
                                    .as_i64()
                                    .or_else(|| bug["id"].as_i64())
                                    .unwrap_or_default();
                                id.to_string()
                            });
                        let sev = bug["severity"].as_str().unwrap_or("unknown");
                        let st = bug["lifecycle_status"].as_str().unwrap_or("unknown");
                        let title = bug["title"].as_str().unwrap_or("(untitled)");
                        let sec_tag = format_bug_security_badge(bug);
                        println!(
                            "  {} [{:<8}] [{:<12}] ({:<9}) {}",
                            label, sev, sec_tag, st, title
                        );
                    }
                }
            }
            Ok(())
        }
        BugCommands::Show { id } => {
            let query_param = bug_query_param(&id);
            let resp = check_response(
                client
                    .get(format!("{}/api/bug", base_url))
                    .query(&[query_param])
                    .send()
                    .await?,
            )
            .await?;
            let body: Value = resp.json().await?;
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&body)?);
                }
                OutputFormat::Text => {
                    let label = body["slug"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| body["bugid"].as_str().filter(|s| !s.is_empty()))
                        .map(str::to_string)
                        .unwrap_or_else(|| id.clone());
                    let title = body["title"].as_str().unwrap_or("(untitled)");
                    let sev = body["severity"].as_str().unwrap_or("unknown");
                    let st = body["lifecycle_status"].as_str().unwrap_or("unknown");
                    let assignee = body["assignee"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("unassigned");
                    println!("{}: {}", label, title);
                    println!(
                        "Severity: {} | Status: {} | Assignee: {}",
                        sev, st, assignee
                    );
                    if let Some(sec_line) = format_bug_security_detail(&body) {
                        println!("Security: {}", sec_line);
                    }
                    if let Some(desc) = body["description"]
                        .as_str()
                        .or_else(|| body["report"].as_str())
                    {
                        println!("\n{}", desc);
                    }
                }
            }
            Ok(())
        }
        BugCommands::Action {
            id,
            action,
            comment,
            comment_file,
            kind,
            assignee,
            duplicate_of,
        } => {
            let resolved_comment = match (comment, comment_file) {
                (Some(c), None) => Some(c),
                (None, Some(path)) if path == "-" => {
                    use tokio::io::AsyncReadExt;
                    let mut buf = String::new();
                    tokio::io::stdin()
                        .read_to_string(&mut buf)
                        .await
                        .context("Failed to read comment body from stdin")?;
                    Some(buf)
                }
                (None, Some(path)) => Some(
                    tokio::fs::read_to_string(&path)
                        .await
                        .with_context(|| format!("Failed to read comment file {:?}", path))?,
                ),
                (None, None) => None,
                (Some(_), Some(_)) => {
                    anyhow::bail!("Cannot specify both --comment and --comment-file");
                }
            };

            let mut map = serde_json::Map::new();
            map.insert("action".to_string(), Value::String(action.clone()));
            match action.as_str() {
                "comment" => {
                    if assignee.is_some() || duplicate_of.is_some() {
                        anyhow::bail!(
                            "Action 'comment' does not accept --assignee or --duplicate-of"
                        );
                    }
                    let text = resolved_comment
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Action 'comment' requires non-empty --comment or --comment-file"
                            )
                        })?;
                    map.insert("content".to_string(), Value::String(text));
                    if let Some(raw_kind) = kind {
                        let parsed = sashiko::api::BugCommentKind::parse(&raw_kind).ok_or_else(
                            || {
                                anyhow::anyhow!(
                                    "Unsupported comment kind '{}'. Valid kinds: comment, proposed_fix, reproducer",
                                    raw_kind
                                )
                            },
                        )?;
                        map.insert(
                            "kind".to_string(),
                            Value::String(parsed.as_str().to_string()),
                        );
                    }
                }
                "close" | "dismiss" | "evaluate_security" => {
                    if kind.is_some() || assignee.is_some() || duplicate_of.is_some() {
                        anyhow::bail!(
                            "Action '{}' does not accept --kind, --assignee, or --duplicate-of",
                            action
                        );
                    }
                    if let Some(c) = resolved_comment {
                        map.insert("reason".to_string(), Value::String(c));
                    }
                }
                "mark_duplicate" => {
                    if kind.is_some() || assignee.is_some() {
                        anyhow::bail!(
                            "Action 'mark_duplicate' does not accept --kind or --assignee"
                        );
                    }
                    let dup = duplicate_of
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            anyhow::anyhow!("Action 'mark_duplicate' requires --duplicate-of <ID>")
                        })?;
                    let dup_trimmed = dup.trim();
                    if let Ok(dup_id) = dup_trimmed.parse::<i64>() {
                        map.insert("duplicate_of_id".to_string(), Value::from(dup_id));
                    } else {
                        map.insert(
                            "duplicate_of_bugid".to_string(),
                            Value::String(dup_trimmed.to_string()),
                        );
                    }
                    if let Some(c) = resolved_comment {
                        map.insert("reasoning".to_string(), Value::String(c));
                    }
                }
                "assign" => {
                    if kind.is_some() || duplicate_of.is_some() {
                        anyhow::bail!("Action 'assign' does not accept --kind or --duplicate-of");
                    }
                    let raw = assignee.ok_or_else(|| {
                        anyhow::anyhow!(
                            "Action 'assign' requires --assignee <EMAIL> (or --assignee \"\" to unassign)"
                        )
                    })?;
                    let assignee_val = if raw.trim().is_empty() {
                        Value::Null
                    } else {
                        Value::String(raw)
                    };
                    map.insert("assignee".to_string(), assignee_val);
                    if let Some(c) = resolved_comment {
                        map.insert("reason".to_string(), Value::String(c));
                    }
                }
                _ => {
                    anyhow::bail!(
                        "Unsupported bug action '{}'. Valid actions: comment, close, dismiss, mark_duplicate, assign, evaluate_security",
                        action
                    );
                }
            }
            let query_param = bug_query_param(&id);
            let resp = check_response(
                client
                    .post(format!("{}/api/bug/action", base_url))
                    .query(&[query_param])
                    .json(&Value::Object(map))
                    .send()
                    .await?,
            )
            .await?;
            let body: Value = resp.json().await?;
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&body)?);
                }
                OutputFormat::Text => {
                    println!("Bug {} updated ({}).", id, action);
                }
            }
            Ok(())
        }
    }
}

async fn handle_token(
    client: &Client,
    base_url: &str,
    action: TokenCommands,
    format: OutputFormat,
) -> Result<()> {
    match action {
        TokenCommands::Create {
            email,
            access,
            days,
        } => {
            let mut map = serde_json::Map::new();
            map.insert("max_bug_access".to_string(), Value::String(access));
            map.insert("expires_in_days".to_string(), Value::from(days));
            if let Some(em) = email {
                map.insert("email".to_string(), Value::String(em));
            }
            let resp = check_response(
                client
                    .post(format!("{}/api/auth/token", base_url))
                    .json(&Value::Object(map))
                    .send()
                    .await?,
            )
            .await?;
            let body: Value = resp.json().await?;
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&body)?);
                }
                OutputFormat::Text => {
                    let token = body
                        .get("token")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("API response missing 'token' field"))?;
                    println!("{}", token);
                }
            }
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_submit(
    client: &Client,
    base_url: &str,
    input: Option<String>,
    explicit_type: Option<SubmitType>,
    repo: Option<PathBuf>,
    baseline: Option<String>,
    skip_subjects: Option<Vec<String>>,
    only_subjects: Option<Vec<String>>,
    format: OutputFormat,
) -> Result<()> {
    let url = format!("{}/api/submit", base_url);

    // DWIM Detection Logic
    let (submission_type, target) = if let Some(t) = explicit_type {
        (t, input.unwrap_or_else(|| "HEAD".to_string()))
    } else {
        // Auto-detect based on input
        if let Some(s) = input {
            if s == "-" {
                (SubmitType::Mbox, s)
            } else if s.contains("..") {
                (SubmitType::Range, s)
            } else if s.contains('@') && !s.contains('/') && !s.contains('\\') {
                // If it looks like an email address/msgid and doesn't look like a path, assume Thread
                (SubmitType::Thread, s)
            } else if PathBuf::from(&s).exists() {
                // If it's a file, assume mbox. If it's a dir, maybe repo?
                // For safety, if it looks like a commit (hex), prefer Remote unless file exists.
                // But filenames can look like anything.
                // Sashiko deals with mbox files primarily.
                let p = PathBuf::from(&s);
                if p.is_file() {
                    (SubmitType::Mbox, s)
                } else {
                    // Not a file, assume commit ref
                    (SubmitType::Remote, s)
                }
            } else {
                // Not a file on disk (or we can't see it). Assume commit ref.
                (SubmitType::Remote, s)
            }
        } else {
            // No input provided.
            // Check if stdin is piped
            if !std::io::stdin().is_terminal() {
                (SubmitType::Mbox, "-".to_string())
            } else {
                // Default to HEAD
                (SubmitType::Remote, "HEAD".to_string())
            }
        }
    };

    let payload = match submission_type {
        SubmitType::Mbox => {
            let raw_bytes = if target == "-" {
                let mut buffer = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut buffer)
                    .context("Failed to read from stdin")?;
                buffer
            } else {
                std::fs::read(&target)
                    .with_context(|| format!("Failed to read file {:?}", target))?
            };

            let content = prepare_mbox_payload(raw_bytes)?;
            SubmitRequest::Inject {
                raw: content,
                base_commit: baseline,
                skip_subjects: skip_subjects.clone(),
                only_subjects: only_subjects.clone(),
            }
        }
        SubmitType::Remote => {
            let repo_path = repo.map(|p| p.to_string_lossy().to_string());

            SubmitRequest::Remote {
                sha: target,
                repo: repo_path,
                skip_subjects: skip_subjects.clone(),
                only_subjects: only_subjects.clone(),
            }
        }
        SubmitType::Range => {
            let repo_path = repo.map(|p| p.to_string_lossy().to_string());

            SubmitRequest::RemoteRange {
                sha: target,
                repo: repo_path,
                skip_subjects: skip_subjects.clone(),
                only_subjects: only_subjects.clone(),
            }
        }
        SubmitType::Thread => SubmitRequest::Thread { msgid: target },
    };

    let resp = client.post(&url).json(&payload).send().await?;

    if resp.status().is_success() {
        let result: SubmitResponse = resp.json().await?;
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&result)?),
            OutputFormat::Text => {
                print_colored(Color::Green, "Success: ");
                println!("Submission accepted. ID: {}", result.id);
            }
        }
    } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("Submission failed ({}): {}", status, text));
    }

    Ok(())
}

fn prepare_mbox_payload(raw_bytes: Vec<u8>) -> Result<String> {
    if std::str::from_utf8(&raw_bytes).is_ok() {
        return Ok(String::from_utf8(raw_bytes)?);
    }

    let messages = split_mbox(&raw_bytes);
    let mut content = String::with_capacity(raw_bytes.len());

    for msg in messages {
        if let Ok(s) = std::str::from_utf8(msg) {
            // Fast-path: whole mbox is valid UTF-8
            content.push_str(s);
        } else {
            // Slow-path: Check each patch email is valid or not.
            let (meta, _) = parse_email(msg)
                .map_err(|e| anyhow::anyhow!("Failed to parse mbox message: {}", e))?;
            if meta.is_patch_or_cover {
                return Err(anyhow::anyhow!(
                    "Cannot submit: patch \"{}\" contains invalid non-UTF-8 bytes. \
                     Git cannot apply non-UTF-8 diffs. Please re-encode as UTF-8.",
                    meta.subject
                ));
            } else {
                // Replacement characters (U+FFFD) in reply emails are safe
                // because they are only stored for review comments and
                // never applied to git via git am.
                content.push_str(&String::from_utf8_lossy(msg));
            }
        }
        if !content.ends_with('\n') {
            content.push('\n');
        }
    }
    Ok(content)
}

// Split the message in raw mbox without skipping mbox separator, i.e., "From".
fn split_mbox(raw: &[u8]) -> Vec<&[u8]> {
    let mut emails = Vec::new();
    let mut start = 0;
    let mut offset = 0;

    for line in raw.split_inclusive(|&b| b == b'\n') {
        if is_mbox_separator(line) && offset > start {
            emails.push(&raw[start..offset]);
            start = offset;
        }
        offset += line.len();
    }

    if offset > start {
        emails.push(&raw[start..offset]);
    }

    emails
}

// Although src/mbox.rs has the same function and is public, the function
// is behide the server feature gating. Therefore, we need to add a lot of
// conditional compilations to just use it, this might increase maintenance
// workload. Thus, maintain the copy here.
// Reference from mbox::is_mbox_separator() to have an aligned checking.
fn is_mbox_separator(line: &[u8]) -> bool {
    if !line.starts_with(b"From ") {
        return false;
    }

    let mut line = line;
    while let [rest @ .., b'\r' | b'\n'] = line {
        line = rest;
    }

    let len = line.len();

    if len < 30 {
        return false;
    }

    // Check colons in HH:MM:SS and the space before YYYY
    if line[len - 8] != b':' || line[len - 11] != b':' || line[len - 5] != b' ' {
        return false;
    }

    const DAYS: [&[u8]; 7] = [
        b"Mon ", b"Tue ", b"Wed ", b"Thu ", b"Fri ", b"Sat ", b"Sun ",
    ];

    // 2-digit / space-padded day (e.g. "From <sender> Thu Jan  1 00:00:00 1970")
    if len >= 31 && line[len - 25] == b' ' && DAYS.contains(&&line[len - 24..len - 20]) {
        return true;
    }

    // 1-digit day (e.g. "From <sender> Mon Jan 1 00:00:00 2023")
    line[len - 24] == b' ' && DAYS.contains(&&line[len - 23..len - 19])
}

async fn handle_status(client: &Client, base_url: &str, format: OutputFormat) -> Result<()> {
    let url = format!("{}/api/stats", base_url);
    let resp = client.get(&url).send().await?;

    if resp.status().is_success() {
        let stats: Value = resp.json().await?;

        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&stats)?),
            OutputFormat::Text => {
                print_colored(Color::Cyan, "Server Status:\n");
                println!(
                    "  Version:   {}",
                    stats["version"].as_str().unwrap_or("unknown")
                );
                println!("  Messages:  {}", stats["messages"]);
                println!("  Patchsets: {}", stats["patchsets"]);

                if let Some(breakdown) = stats.get("breakdown") {
                    println!("\nQueue Breakdown:");
                    let items = [
                        ("Pending", "pending"),
                        ("In Review", "reviewing"),
                        ("Reviewed", "reviewed"),
                        ("Failed", "failed"),
                        ("Apply Failed", "failed_to_apply"),
                        ("Incomplete", "incomplete"),
                    ];

                    let zero = serde_json::json!(0);
                    for (label, key) in items {
                        let val = breakdown.get(key).unwrap_or(&zero);
                        println!("  {:<15} {}", label, val);
                    }
                }
            }
        }
    } else {
        return Err(anyhow::anyhow!("Failed to get status: {}", resp.status()));
    }

    Ok(())
}

async fn handle_list(
    client: &Client,
    base_url: &str,
    page: usize,
    per_page: usize,
    filter: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    let mut url = format!(
        "{}/api/patchsets?page={}&per_page={}",
        base_url, page, per_page
    );
    if let Some(q) = filter {
        url.push_str(&format!("&q={}", q));
    }

    let resp = client.get(&url).send().await?;

    if resp.status().is_success() {
        let data: PatchsetsResponse = resp.json().await?;

        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&data)?),
            OutputFormat::Text => {
                if data.items.is_empty() {
                    println!("No items found.");
                    return Ok(());
                }

                println!(
                    "{:<10} {:<18} {:<50} {:<20}",
                    "ID", "Status", "Subject", "Date"
                );
                println!("{:-<10} {:-<18} {:-<50} {:-<20}", "", "", "", "");

                for item in data.items {
                    let status_str = item.status.as_deref().unwrap_or("Unknown");

                    let status_color = match status_str {
                        "Reviewed" => Color::Green,
                        "Embargoed" => Color::Magenta,
                        "Failed" | "Error" | "Failed To Apply" => Color::Red,
                        "Pending" | "In Review" => Color::Yellow,
                        "Cancelled" => Color::Red,
                        _ => Color::White,
                    };

                    print!("{:<10} ", item.id);
                    print_colored(status_color, &format!("{:<18}", status_str));

                    let subject = item.subject.unwrap_or_else(|| "(no subject)".to_string());
                    let subject_display = format_subject(&subject);

                    let date_display = if let Some(ts) = item.date {
                        format_timestamp(ts)
                    } else {
                        "-".to_string()
                    };

                    println!(" {:<50} {}", subject_display, date_display);
                }

                println!(
                    "\nPage {} of {} (Total: {})",
                    data.page,
                    data.total.div_ceil(data.per_page),
                    data.total
                );
            }
        }
    } else {
        return Err(anyhow::anyhow!(
            "Failed to list patchsets: {}",
            resp.status()
        ));
    }

    Ok(())
}

fn format_subject(subject: &str) -> String {
    if subject.len() > 48 {
        format!("{}...", utf8_prefix(subject, 45))
    } else {
        subject.to_string()
    }
}

fn review_has_issues(review: &Value) -> bool {
    review
        .get("inline_review")
        .and_then(|s| s.as_str())
        .is_some_and(|inline| !inline.is_empty() && inline != "No issues found.")
}

fn review_has_new_issues(review: &Value) -> bool {
    if let Some(output_str) = review.get("output").and_then(|o| o.as_str())
        && let Ok(output_json) = serde_json::from_str::<Value>(output_str)
        && let Some(findings) = output_json.get("findings").and_then(|f| f.as_array())
    {
        return findings.iter().any(|f| {
            let preexisting = f
                .get("preexisting")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            !preexisting
        });
    }
    review_has_issues(review)
}

fn find_best_review_for_patch(patch_id: i64, reviews: &[Value]) -> Option<&Value> {
    let refs: Vec<&Value> = reviews.iter().collect();
    find_best_review_for_patch_refs(patch_id, &refs)
}

fn find_best_review_for_patch_refs<'a>(patch_id: i64, reviews: &[&'a Value]) -> Option<&'a Value> {
    let mut best: Option<&Value> = None;
    for r in reviews {
        if r.get("patch_id").and_then(|id| id.as_i64()) != Some(patch_id) {
            continue;
        }
        let status = r.get("status").and_then(|s| s.as_str());
        let current_status = best.and_then(|pr| pr.get("status").and_then(|s| s.as_str()));
        if status == Some("Reviewed") || current_status != Some("Reviewed") {
            best = Some(r);
        }
    }
    best
}

fn review_result_label(review: &Value) -> &str {
    if review_has_new_issues(review) {
        "Issues Found"
    } else {
        review.get("status").and_then(|s| s.as_str()).unwrap_or("")
    }
}

async fn fetch_patchset(client: &Client, base_url: &str, id: &str) -> Result<Value> {
    let resp = client
        .get(format!("{}/api/patch", base_url))
        .query(&[("id", id)])
        .send()
        .await?;
    if resp.status().is_success() {
        Ok(resp.json().await?)
    } else {
        Err(anyhow::anyhow!(
            "Failed to fetch patchset: {}",
            resp.status()
        ))
    }
}

fn print_patch_line(patch: &Value, review: Option<&Value>, show_inline: bool) {
    let idx = patch["part_index"].as_i64().unwrap_or(0);
    let status = patch["status"].as_str().unwrap_or("");
    let apply_err = patch["apply_error"].as_str();

    print!("  [{}] {}", idx, patch["subject"].as_str().unwrap_or(""));
    if !status.is_empty() && status != "Pending" {
        print!(" (");
        let color = match status {
            "Failed" | "Failed To Apply" | "Error" => Color::Red,
            "Embargoed" => Color::Magenta,
            _ => Color::Green,
        };
        print_colored(color, status);
        print!(")");
    }

    if let Some(rev) = review {
        let has_issues = review_has_new_issues(rev);
        let rev_status = rev.get("status").and_then(|s| s.as_str()).unwrap_or("");
        print!(" [");
        let color = if has_issues {
            Color::Yellow
        } else if rev_status == "Failed" {
            Color::Red
        } else {
            Color::Green
        };
        print_colored(color, review_result_label(rev));
        print!("]");
    }
    println!();

    if let Some(err) = apply_err {
        print_colored(Color::Red, "      Error: ");
        println!("{}", err.trim());
    }

    if show_inline
        && let Some(rev) = review
        && let Some(inline) = rev.get("inline_review").and_then(|s| s.as_str())
        && !inline.is_empty()
        && inline != "No issues found."
    {
        println!("{}", inline.trim());
        println!();
    }
}

async fn handle_show(
    client: &Client,
    base_url: &str,
    mut id: String,
    watch: bool,
    format: OutputFormat,
    opts: ShowOptions,
) -> Result<()> {
    if id == "latest" {
        let list_url = format!("{}/api/patchsets?page=1&per_page=1", base_url);
        let resp = client.get(&list_url).send().await?;
        if resp.status().is_success() {
            let data: PatchsetsResponse = resp.json().await?;
            if let Some(latest) = data.items.first() {
                id = latest
                    .slug
                    .clone()
                    .or_else(|| latest.message_id.clone())
                    .unwrap_or_else(|| latest.id.to_string());
            } else {
                return Err(anyhow::anyhow!("No patchsets found"));
            }
        } else {
            return Err(anyhow::anyhow!(
                "Failed to find latest patchset: {}",
                resp.status()
            ));
        }
    }

    if let Some(ref diff_id) = opts.diff {
        return handle_show_diff(client, base_url, &id, diff_id, &format).await;
    }

    let mut last_status = String::new();
    loop {
        let resp = client
            .get(format!("{}/api/patch", base_url))
            .query(&[("id", id.as_str())])
            .send()
            .await?;

        if resp.status().is_success() {
            let mut details: Value = resp.json().await?;
            let status = details["status"].as_str().unwrap_or("").to_string();

            let is_terminal = matches!(
                status.as_str(),
                "Reviewed" | "Failed" | "Error" | "Cancelled" | "Embargoed" | "Failed To Apply"
            );

            if watch && status != last_status {
                if matches!(format, OutputFormat::Text) {
                    println!(
                        "[{}] Status: {}",
                        chrono::Local::now().format("%H:%M:%S"),
                        status
                    );
                }
                last_status = status.clone();
            }

            if watch && !is_terminal {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }

            let mut review_data = None;
            if status == "Reviewed"
                || status == "Embargoed"
                || status == "Failed"
                || status == "Failed To Apply"
            {
                let latest_review_id = details
                    .get("reviews")
                    .and_then(|r| r.as_array())
                    .and_then(|arr| arr.last())
                    .and_then(|r| r.get("id"))
                    .and_then(|i| i.as_i64());
                let review_url = match latest_review_id {
                    Some(rev_id) => format!("{}/api/review_log?id={}", base_url, rev_id),
                    None => format!("{}/api/review_log?patchset_id={}", base_url, details["id"]),
                };
                let review_resp = client.get(&review_url).send().await?;

                if review_resp.status().is_success() {
                    review_data = Some(review_resp.json::<Value>().await?);
                }
            }

            let patches = details
                .get("patches")
                .and_then(|p| p.as_array())
                .cloned()
                .unwrap_or_default();
            let reviews = details
                .get("reviews")
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default();

            let reviews_filtered: Vec<&Value> = if let Some(since_id) = opts.since {
                reviews
                    .iter()
                    .filter(|r| r.get("id").and_then(|i| i.as_i64()).unwrap_or(0) > since_id)
                    .collect()
            } else {
                reviews.iter().collect()
            };

            if opts.summary {
                return show_summary(&details, &patches, &reviews_filtered, &format, &opts);
            }

            if let Some(patch_idx) = opts.patch {
                return show_single_patch(
                    patch_idx,
                    &patches,
                    &reviews_filtered,
                    &format,
                    opts.inline,
                );
            }

            if opts.issues {
                return show_issues(&patches, &reviews_filtered, &format, opts.inline);
            }

            match format {
                OutputFormat::Json => {
                    if let Some(r) = review_data {
                        details["review"] = r;
                    }
                    println!("{}", serde_json::to_string_pretty(&details)?);
                }
                OutputFormat::Text => {
                    print_colored(Color::Cyan, "Patchset Details:\n");
                    println!("  ID:        {}", details["id"]);
                    println!("  Subject:   {}", details["subject"].as_str().unwrap_or(""));
                    println!("  Author:    {}", details["author"].as_str().unwrap_or(""));
                    let status_str = details["status"].as_str().unwrap_or("");
                    if status_str == "Embargoed" {
                        if let Some(until_ts) =
                            details.get("embargo_until").and_then(|u| u.as_i64())
                        {
                            println!(
                                "  Status:    Embargoed until {}",
                                format_timestamp(until_ts)
                            );
                        } else {
                            println!("  Status:    Embargoed");
                        }
                    } else {
                        println!("  Status:    {}", status_str);
                    }

                    if let Some(ts) = details["date"].as_i64() {
                        println!("  Date:      {}", format_timestamp(ts));
                    }

                    if let Some(reason) = details.get("failed_reason").and_then(|r| r.as_str()) {
                        print_colored(Color::Red, "\nFailure Reason: ");
                        println!("{}", reason);
                    }

                    println!("\nPatches ({}):", patches.len());
                    for patch in &patches {
                        let p_id = patch["id"].as_i64().unwrap_or(0);
                        let review = find_best_review_for_patch(p_id, &reviews);
                        print_patch_line(patch, review, opts.inline);
                    }

                    if let Some(review) = review_data {
                        println!("\nReview Summary:");
                        if let Some(verdict) = review.get("verdict").and_then(|v| v.as_str()) {
                            let color = match verdict {
                                "LGTM" => Color::Green,
                                "Request Changes" => Color::Red,
                                _ => Color::Yellow,
                            };
                            print!("  Verdict: ");
                            print_colored(color, verdict);
                            println!();
                        }

                        if let Some(model) = review.get("model").and_then(|m| m.as_str()) {
                            println!("  Model:   {}", model);
                        }

                        if let Some(summary) = review.get("summary").and_then(|s| s.as_str())
                            && summary != "No summary available."
                            && !summary.is_empty()
                        {
                            println!("\n{}", summary.trim());
                        }

                        println!();
                        for patch in &patches {
                            let idx = patch["part_index"].as_i64().unwrap_or(0);
                            let subject = patch["subject"].as_str().unwrap_or("");
                            let p_id = patch["id"].as_i64().unwrap_or(0);

                            if let Some(r) = find_best_review_for_patch(p_id, &reviews)
                                && let Some(output_str) = r.get("output").and_then(|o| o.as_str())
                                && let Ok(output_json) = from_str::<Value>(output_str)
                                && let Some(findings) =
                                    output_json.get("findings").and_then(|f| f.as_array())
                            {
                                let inline = r.get("inline_review").and_then(|s| s.as_str());
                                print_findings_summary(
                                    &format!("Patch {}: {}", idx, subject),
                                    findings,
                                    inline,
                                    SummaryMode::Patch,
                                );
                            }
                        }
                    } else if let Some(logs) = details.get("baseline_logs").and_then(|l| l.as_str())
                        && status == "Failed To Apply"
                    {
                        println!("\nBaseline Logs:\n{}", logs);
                    }
                }
            }
            break;
        } else {
            return Err(anyhow::anyhow!(
                "Failed to show patchset: {}",
                resp.status()
            ));
        }
    }

    Ok(())
}

fn show_summary(
    details: &Value,
    patches: &[Value],
    reviews: &[&Value],
    format: &OutputFormat,
    opts: &ShowOptions,
) -> Result<()> {
    let ps_id = details["id"].as_i64().unwrap_or(0);
    let ps_status = details["status"].as_str().unwrap_or("");
    let total = patches.len();

    let mut reviewed_clean = 0usize;
    let mut reviewed_issues = 0usize;
    let mut in_review = 0usize;
    let mut not_started = 0usize;
    let mut failed = 0usize;
    let mut latest_review_id: i64 = 0;
    let mut issues_list: Vec<(i64, String)> = Vec::new();

    for patch in patches {
        let p_id = patch["id"].as_i64().unwrap_or(0);
        let matching: Vec<&&Value> = reviews
            .iter()
            .filter(|r| r.get("patch_id").and_then(|id| id.as_i64()) == Some(p_id))
            .collect();

        if matching.is_empty() {
            not_started += 1;
            continue;
        }

        let best = matching
            .iter()
            .filter(|r| r.get("status").and_then(|s| s.as_str()) == Some("Reviewed"))
            .max_by_key(|r| r.get("id").and_then(|i| i.as_i64()).unwrap_or(0))
            .or_else(|| matching.last());

        if let Some(rev) = best {
            let rev_id = rev.get("id").and_then(|i| i.as_i64()).unwrap_or(0);
            if rev_id > latest_review_id {
                latest_review_id = rev_id;
            }

            match rev.get("status").and_then(|s| s.as_str()).unwrap_or("") {
                "Reviewed" => {
                    if review_has_new_issues(rev) {
                        reviewed_issues += 1;
                        let idx = patch["part_index"].as_i64().unwrap_or(0);
                        let subject = patch["subject"].as_str().unwrap_or("").to_string();
                        issues_list.push((idx, subject));
                    } else {
                        reviewed_clean += 1;
                    }
                }
                "Failed" | "Error" => failed += 1,
                _ => in_review += 1,
            }
        }
    }

    match format {
        OutputFormat::Json => {
            let issues_json: Vec<Value> = issues_list
                .iter()
                .map(|(idx, subject)| {
                    serde_json::json!({
                        "part_index": idx,
                        "subject": subject,
                    })
                })
                .collect();
            let summary = serde_json::json!({
                "patchset_id": ps_id,
                "total_patches": total,
                "status": ps_status,
                "reviewed_clean": reviewed_clean,
                "reviewed_issues": reviewed_issues,
                "in_review": in_review,
                "not_started": not_started,
                "failed": failed,
                "latest_review_id": latest_review_id,
                "issues": issues_json,
            });
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!("PS {} ({} patches) — Status: {}", ps_id, total, ps_status);
            println!(
                "  Reviewed:    {:>3}  (clean: {}, issues: {})",
                reviewed_clean + reviewed_issues,
                reviewed_clean,
                reviewed_issues
            );
            println!("  In Review:   {:>3}", in_review);
            println!("  Not Started: {:>3}", not_started);
            println!("  Failed:      {:>3}", failed);

            if !issues_list.is_empty() && !opts.issues {
                println!("\nIssues Found:");
                for (idx, subject) in &issues_list {
                    println!("  [{}] {}", idx, subject);
                }
            }

            if opts.issues {
                println!();
                let all_reviews: Vec<&Value> = reviews.to_vec();
                for patch in patches {
                    let p_id = patch["id"].as_i64().unwrap_or(0);
                    if let Some(rev) = find_best_review_for_patch_refs(p_id, &all_reviews)
                        && review_has_new_issues(rev)
                    {
                        print_patch_line(patch, Some(rev), opts.inline);
                    }
                }
            }
        }
    }
    Ok(())
}

fn show_single_patch(
    patch_idx: i64,
    patches: &[Value],
    reviews: &[&Value],
    format: &OutputFormat,
    show_inline: bool,
) -> Result<()> {
    let patch = patches
        .iter()
        .find(|p| p["part_index"].as_i64() == Some(patch_idx));

    let patch = match patch {
        Some(p) => p,
        None => return Err(anyhow::anyhow!("Patch {} not found", patch_idx)),
    };

    let p_id = patch["id"].as_i64().unwrap_or(0);
    let all_reviews: Vec<&Value> = reviews.to_vec();
    let review = find_best_review_for_patch_refs(p_id, &all_reviews);

    match format {
        OutputFormat::Json => {
            let result_label = review.map(review_result_label).unwrap_or("");
            let inline = review
                .and_then(|r| r.get("inline_review").and_then(|s| s.as_str()))
                .unwrap_or("");
            let review_id = review
                .and_then(|r| r.get("id").and_then(|i| i.as_i64()))
                .unwrap_or(0);
            let rev_status = review
                .and_then(|r| r.get("status").and_then(|s| s.as_str()))
                .unwrap_or("");

            let out = serde_json::json!({
                "part_index": patch_idx,
                "subject": patch["subject"].as_str().unwrap_or(""),
                "status": rev_status,
                "result": result_label,
                "inline_review": inline,
                "review_id": review_id,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Text => {
            print_patch_line(patch, review, show_inline);

            if let Some(rev) = review
                && let Some(output_str) = rev.get("output").and_then(|o| o.as_str())
                && let Ok(output_json) = from_str::<Value>(output_str)
                && let Some(findings) = output_json.get("findings").and_then(|f| f.as_array())
            {
                let idx = patch["part_index"].as_i64().unwrap_or(0);
                let subject = patch["subject"].as_str().unwrap_or("");
                let inline = rev.get("inline_review").and_then(|s| s.as_str());
                print_findings_summary(
                    &format!("Patch {}: {}", idx, subject),
                    findings,
                    inline,
                    SummaryMode::Patch,
                );
            }
        }
    }
    Ok(())
}

fn show_issues(
    patches: &[Value],
    reviews: &[&Value],
    format: &OutputFormat,
    show_inline: bool,
) -> Result<()> {
    let all_reviews: Vec<&Value> = reviews.to_vec();
    let mut issue_patches: Vec<(&Value, &Value)> = Vec::new();

    for patch in patches {
        let p_id = patch["id"].as_i64().unwrap_or(0);
        if let Some(rev) = find_best_review_for_patch_refs(p_id, &all_reviews)
            && review_has_new_issues(rev)
        {
            issue_patches.push((patch, rev));
        }
    }

    match format {
        OutputFormat::Json => {
            let items: Vec<Value> = issue_patches
                .iter()
                .map(|(patch, rev)| {
                    serde_json::json!({
                        "part_index": patch["part_index"].as_i64().unwrap_or(0),
                        "subject": patch["subject"].as_str().unwrap_or(""),
                        "review_id": rev.get("id").and_then(|i| i.as_i64()).unwrap_or(0),
                        "inline_review": rev.get("inline_review").and_then(|s| s.as_str()).unwrap_or(""),
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&Value::Array(items))?);
        }
        OutputFormat::Text => {
            if issue_patches.is_empty() {
                println!("No issues found.");
                return Ok(());
            }
            for (patch, rev) in &issue_patches {
                print_patch_line(patch, Some(rev), show_inline);

                if !show_inline
                    && let Some(output_str) = rev.get("output").and_then(|o| o.as_str())
                    && let Ok(output_json) = from_str::<Value>(output_str)
                    && let Some(findings) = output_json.get("findings").and_then(|f| f.as_array())
                {
                    let idx = patch["part_index"].as_i64().unwrap_or(0);
                    let subject = patch["subject"].as_str().unwrap_or("");
                    let inline = rev.get("inline_review").and_then(|s| s.as_str());
                    print_findings_summary(
                        &format!("Patch {}: {}", idx, subject),
                        findings,
                        inline,
                        SummaryMode::Patch,
                    );
                }
            }
        }
    }
    Ok(())
}

async fn handle_show_diff(
    client: &Client,
    base_url: &str,
    current_id: &str,
    other_id: &str,
    format: &OutputFormat,
) -> Result<()> {
    let current = fetch_patchset(client, base_url, current_id).await?;
    let other = fetch_patchset(client, base_url, other_id).await?;

    let current_patches = current
        .get("patches")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    let other_patches = other
        .get("patches")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    let current_reviews = current
        .get("reviews")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    let other_reviews = other
        .get("reviews")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();

    let current_ps_id = current["id"].as_i64().unwrap_or(0);
    let other_ps_id = other["id"].as_i64().unwrap_or(0);

    struct PatchDiff {
        part_index: i64,
        subject: String,
        old_result: String,
        new_result: String,
        is_new: bool,
        is_removed: bool,
    }

    let mut diffs: Vec<PatchDiff> = Vec::new();

    for cp in &current_patches {
        let idx = cp["part_index"].as_i64().unwrap_or(0);
        let subject = cp["subject"].as_str().unwrap_or("").to_string();
        let cp_id = cp["id"].as_i64().unwrap_or(0);
        let c_rev = find_best_review_for_patch(cp_id, &current_reviews);
        let new_result = c_rev
            .map(|r| review_result_label(r).to_string())
            .unwrap_or_else(|| "Not Started".to_string());

        let matched = other_patches.iter().find(|op| {
            op["subject"].as_str().unwrap_or("") == subject
                || op["part_index"].as_i64() == Some(idx)
        });

        if let Some(op) = matched {
            let op_id = op["id"].as_i64().unwrap_or(0);
            let o_rev = find_best_review_for_patch(op_id, &other_reviews);
            let old_result = o_rev
                .map(|r| review_result_label(r).to_string())
                .unwrap_or_else(|| "Not Started".to_string());

            diffs.push(PatchDiff {
                part_index: idx,
                subject,
                old_result,
                new_result,
                is_new: false,
                is_removed: false,
            });
        } else {
            diffs.push(PatchDiff {
                part_index: idx,
                subject,
                old_result: String::new(),
                new_result,
                is_new: true,
                is_removed: false,
            });
        }
    }

    for op in &other_patches {
        let subject = op["subject"].as_str().unwrap_or("");
        let idx = op["part_index"].as_i64().unwrap_or(0);
        let already_matched = current_patches.iter().any(|cp| {
            cp["subject"].as_str().unwrap_or("") == subject
                || cp["part_index"].as_i64() == Some(idx)
        });
        if !already_matched {
            let op_id = op["id"].as_i64().unwrap_or(0);
            let o_rev = find_best_review_for_patch(op_id, &other_reviews);
            let old_result = o_rev
                .map(|r| review_result_label(r).to_string())
                .unwrap_or_else(|| "Not Started".to_string());
            diffs.push(PatchDiff {
                part_index: idx,
                subject: subject.to_string(),
                old_result,
                new_result: String::new(),
                is_new: false,
                is_removed: true,
            });
        }
    }

    match format {
        OutputFormat::Json => {
            let items: Vec<Value> = diffs
                .iter()
                .map(|d| {
                    let mut obj = serde_json::json!({
                        "part_index": d.part_index,
                        "subject": d.subject,
                    });
                    if d.is_new {
                        obj["change"] = "added".into();
                        obj["result"] = d.new_result.as_str().into();
                    } else if d.is_removed {
                        obj["change"] = "removed".into();
                        obj["result"] = d.old_result.as_str().into();
                    } else if d.old_result != d.new_result {
                        obj["change"] = "changed".into();
                        obj["old_result"] = d.old_result.as_str().into();
                        obj["new_result"] = d.new_result.as_str().into();
                    } else {
                        obj["change"] = "unchanged".into();
                        obj["result"] = d.new_result.as_str().into();
                    }
                    obj
                })
                .collect();
            let out = serde_json::json!({
                "current_patchset": current_ps_id,
                "compared_with": other_ps_id,
                "patches": items,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Text => {
            println!("Diff: PS {} vs PS {}\n", current_ps_id, other_ps_id);
            let changed: Vec<&PatchDiff> = diffs
                .iter()
                .filter(|d| d.is_new || d.is_removed || d.old_result != d.new_result)
                .collect();

            if changed.is_empty() {
                println!("No changes between patchsets.");
            } else {
                for d in &changed {
                    if d.is_new {
                        print_colored(Color::Green, "  + ");
                        println!("[{}] {} ({})", d.part_index, d.subject, d.new_result);
                    } else if d.is_removed {
                        print_colored(Color::Red, "  - ");
                        println!("[{}] {} (was: {})", d.part_index, d.subject, d.old_result);
                    } else {
                        print_colored(Color::Yellow, "  ~ ");
                        println!(
                            "[{}] {} ({} -> {})",
                            d.part_index, d.subject, d.old_result, d.new_result
                        );
                    }
                }
            }

            let unchanged_count = diffs.len() - changed.len();
            if unchanged_count > 0 {
                println!("\n  {} patches unchanged", unchanged_count);
            }
        }
    }
    Ok(())
}

async fn handle_rerun(
    client: &Client,
    base_url: &str,
    id: i64,
    format: OutputFormat,
) -> Result<()> {
    let url = format!("{}/api/patchset/rerun?id={}", base_url, id);
    let resp = client.post(&url).send().await?;

    if resp.status().is_success() {
        let result: serde_json::Value = resp.json().await?;
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&result)?),
            OutputFormat::Text => {
                print_colored(Color::Green, "Rerun queued: ");
                println!("Patchset {} has been re-added to the review queue.", id);
            }
        }
    } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("Rerun failed ({}): {}", status, text));
    }

    Ok(())
}

async fn handle_cancel(
    client: &Client,
    base_url: &str,
    id: i64,
    force: bool,
    format: OutputFormat,
) -> Result<()> {
    let url = format!("{}/api/patchset/cancel?id={}&force={}", base_url, id, force);
    let resp = client.post(&url).send().await?;

    if resp.status().is_success() {
        let result: serde_json::Value = resp.json().await?;
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&result)?),
            OutputFormat::Text => {
                let status = result["status"].as_str().unwrap_or("");
                if status == "cancelled" {
                    print_colored(Color::Green, "Cancelled: ");
                    println!("Patchset {} has been cancelled.", id);
                } else {
                    print_colored(Color::Yellow, "Not modified: ");
                    println!(
                        "{}",
                        result["reason"]
                            .as_str()
                            .unwrap_or("Patchset could not be cancelled.")
                    );
                }
            }
        }
    } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("Cancel failed ({}): {}", status, text));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_local(
    client: &Client,
    base_url: &str,
    input: String,
    baseline: Option<String>,
    repo: Option<PathBuf>,
    no_ai: bool,
    custom_prompt: Option<String>,
    force_local: bool,
    interactive: bool,
    agent: bool,
    format: OutputFormat,
) -> Result<()> {
    let ReviewProfile::Project(project) = project() else {
        anyhow::bail!("For a GNOME review, run sashiko review --project gnome in the checkout.");
    };
    // Determine repository path
    let repo_path = if let Some(r) = repo {
        r
    } else {
        let cwd = std::env::current_dir().context("Failed to get current directory")?;
        // Verify CWD is a git repo
        if !cwd.join(".git").exists() {
            return Err(anyhow::anyhow!(
                "Current directory is not a git repository. Use --repo to specify one."
            ));
        }
        cwd
    };

    // Check if server is running (unless --force-local or --agent)
    if !force_local
        && !agent
        && let Ok(settings) = Settings::new()
    {
        let addr = format!("{}:{}", settings.server.host, settings.server.port);
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            // Server is running — submit via API
            let submit_type = if input.contains("..") {
                SubmitType::Range
            } else {
                SubmitType::Remote
            };
            let repo_str = Some(repo_path.to_string_lossy().to_string());

            let url = format!("{}/api/submit", base_url);
            let payload = match submit_type {
                SubmitType::Range => SubmitRequest::RemoteRange {
                    sha: input.clone(),
                    repo: repo_str,
                    skip_subjects: None,
                    only_subjects: None,
                },
                _ => SubmitRequest::Remote {
                    sha: input.clone(),
                    repo: repo_str,
                    skip_subjects: None,
                    only_subjects: None,
                },
            };

            let resp = client.post(&url).json(&payload).send().await?;
            if resp.status().is_success() {
                let result: SubmitResponse = resp.json().await?;
                print_colored(Color::Green, "Queued: ");
                println!(
                    "Review submitted (ID: {}). View at {}/",
                    result.id, base_url
                );
                println!("\nUse `sashiko-cli show {}` to check progress.", result.id);
            } else {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(anyhow::anyhow!(
                    "Failed to queue review ({}): {}",
                    status,
                    text
                ));
            }
            return Ok(());
        }
    }
    // Cold start path: run review locally via sashiko-review subprocess
    let mut dynamic_prompt = custom_prompt;
    loop {
        eprint_phase(1, 4, &format!("Extracting patches from {}...", input));

        let (review_input, shas) =
            sashiko::local_review::build_review_input_from_git(&repo_path, &input, None).await?;

        eprintln!(
            " ({} commit{})",
            review_input.patches.len(),
            if review_input.patches.len() == 1 {
                ""
            } else {
                "s"
            }
        );

        let review_json =
            serde_json::to_string(&review_input).context("Failed to serialize review input")?;

        // Locate worker binary
        let (worker_bin, worker_subcmd) = find_worker_command()?;

        // Build subprocess args
        let baseline_ref = if let Some(b) = &baseline {
            b.clone()
        } else {
            // Default: parent of first commit
            let first_sha = &shas[0];
            format!("{}^", first_sha)
        };

        let mut args = vec![
            "--baseline".to_string(),
            baseline_ref,
            "--repo".to_string(),
            repo_path.to_string_lossy().to_string(),
            // The worker resolves its own prompts, and without being told the
            // project it resolves the default one's.
            "--project".to_string(),
            project.as_str().to_string(),
        ];

        if no_ai {
            args.push("--no-ai".to_string());
        }
        if agent {
            args.push("--agent".to_string());
        }
        if let Some(prompt) = &dynamic_prompt {
            args.push("--custom-prompt".to_string());
            args.push(prompt.clone());
        }

        eprint_phase(2, 4, "Starting review subprocess...");
        eprintln!();

        // Spawn review subprocess
        let mut cmd = tokio::process::Command::new(&worker_bin);
        if let Some(subcmd) = worker_subcmd {
            cmd.arg(subcmd);
        }
        let mut child = cmd
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env("SASHIKO_LOG_PLAIN", "1")
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Failed to start worker binary: {:?}", worker_bin))?;

        // Write input to stdin
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin
                .write_all(format!("{}\n", review_json).as_bytes())
                .await
                .context("Failed to write to review subprocess stdin")?;
            drop(stdin);
        }

        // Stream stderr for progress, while keeping a bounded tail of the
        // subprocess's log lines. The progress UI consumes these lines, so
        // without the tail a failed review would collapse to a bare "no output"
        // message with its actual cause (a stage error, an auth/quota failure)
        // discarded. On failure we replay the tail so the run explains itself.
        // The worker's own progress lines (stage started, turn n/m, finished)
        // are shown as they arrive: they are the only sign of life during the
        // AI phase. Turn ticks overwrite one line on a terminal and are kept
        // out of the tail, which they would otherwise fill.
        let stderr = child.stderr.take();
        let stderr_is_terminal = std::io::stderr().is_terminal();
        let stderr_handle = tokio::spawn(async move {
            use sashiko::local_review::PROGRESS_LINE_PREFIX;
            use std::collections::VecDeque;
            const STDERR_TAIL_LINES: usize = 100;
            let mut tail: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL_LINES);
            if let Some(stderr) = stderr {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let reader = BufReader::new(stderr);
                let mut lines = reader.lines();
                let mut saw_applying = false;
                let mut saw_ai_review = false;
                let mut turn_line_open = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    if !saw_applying && line.contains("Applying") {
                        saw_applying = true;
                        eprint_phase(2, 4, "Applying patches to worktree...");
                        eprintln!();
                    }
                    if !saw_ai_review && line.contains("Starting AI review") {
                        saw_ai_review = true;
                        eprint_phase(3, 4, "AI review in progress...");
                        eprintln!();
                    }
                    if let Some(progress) = line.strip_prefix(PROGRESS_LINE_PREFIX) {
                        if progress.contains(" turn ") {
                            if stderr_is_terminal {
                                eprint!("\r\x1b[2K      {progress}");
                                turn_line_open = true;
                            }
                            continue;
                        }
                        if turn_line_open {
                            eprint!("\r\x1b[2K");
                            turn_line_open = false;
                        }
                        eprintln!("      {progress}");
                    }
                    if line.contains("AI review completed") {
                        eprint_phase(4, 4, "Review complete.");
                        eprintln!();
                    }
                    if tail.len() == STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
                if turn_line_open {
                    eprintln!();
                }
            }
            tail
        });

        // Capture stdout
        let output = child
            .wait_with_output()
            .await
            .context("Failed to wait for review subprocess")?;

        let stderr_tail = stderr_handle.await.unwrap_or_default();

        let exit_code = output.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();

        // A subprocess that failed before emitting a result, or emitted
        // something that is not a result, has its cause in the log tail;
        // replay it rather than reporting a bare exit code or parse error.
        let replay_tail = || {
            for line in &stderr_tail {
                eprintln!("{line}");
            }
        };
        if stdout.trim().is_empty() {
            replay_tail();
            return Err(anyhow::anyhow!(
                "Review subprocess produced no output (exit code: {})",
                exit_code
            ));
        }

        // Parse the review output
        let result: Value = match serde_json::from_str(stdout.trim()) {
            Ok(value) => value,
            Err(err) => {
                replay_tail();
                return Err(anyhow::anyhow!(
                    "Failed to parse review output JSON: {} (exit code: {})",
                    err,
                    exit_code
                ));
            }
        };

        if agent {
            println!(
                "{}",
                serde_json::to_string_pretty(&sashiko::local_review::format_agent_review_output(
                    &result
                ))?
            );
        } else {
            match format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                }
                OutputFormat::Text => {
                    print_local_review_results(&result, &input);
                }
            }
        }

        // Determine exit code based on findings
        let mut has_error = false;
        if let Some(err) = result.get("error").and_then(|e| e.as_str())
            && !err.is_empty()
        {
            has_error = true;
        }
        let mut has_issues = false;
        if let Some(review) = result.get("review")
            && let Some(findings) = review.get("findings").and_then(|f| f.as_array())
        {
            let counts = count_severities(findings);
            if counts.critical.new > 0
                || counts.high.new > 0
                || counts.medium.new > 0
                || counts.low.new > 0
            {
                has_issues = true;
            }
        }

        if interactive && !agent && (has_error || has_issues) {
            println!(
                "\nIssues found. Please modify the code, or type a rebuttal here, then press Enter to re-run the review... (or Ctrl+C to exit)"
            );
            let mut rebuttal = String::new();
            std::io::stdin().read_line(&mut rebuttal)?;
            if !rebuttal.trim().is_empty() {
                dynamic_prompt = Some(rebuttal.trim().to_string());
            } else {
                dynamic_prompt = None;
            }
            continue;
        }

        if has_error {
            std::process::exit(3);
        }
        if let Some(review) = result.get("review")
            && let Some(findings) = review.get("findings").and_then(|f| f.as_array())
        {
            let counts = count_severities(findings);
            if counts.critical.new > 0 || counts.high.new > 0 {
                std::process::exit(1);
            }
        }

        break;
    } // End of loop

    Ok(())
}

fn eprint_phase(current: usize, total: usize, msg: &str) {
    eprint!("[{}/{}] {}", current, total, msg);
}

fn find_worker_command() -> Result<(PathBuf, Option<&'static str>)> {
    // Try same directory as current executable
    if let Ok(exe) = std::env::current_exe() {
        let dir = exe.parent().unwrap_or(std::path::Path::new("."));
        let candidate = dir.join("sashiko");
        if candidate.exists() {
            return Ok((candidate, Some("worker")));
        }
        if let Some(parent) = dir.parent() {
            let candidate = parent.join("sashiko");
            if candidate.exists() {
                return Ok((candidate, Some("worker")));
            }
        }
        let candidate = dir.join("sashiko-review");
        if candidate.exists() {
            return Ok((candidate, None));
        }
    }

    // Try PATH for sashiko
    if let Ok(output) = std::process::Command::new("which").arg("sashiko").output()
        && output.status.success()
    {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok((PathBuf::from(path), Some("worker")));
    }

    // Try PATH for sashiko-review
    if let Ok(output) = std::process::Command::new("which")
        .arg("sashiko-review")
        .output()
        && output.status.success()
    {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok((PathBuf::from(path), None));
    }

    Err(anyhow::anyhow!(
        "Cannot find sashiko binary.\n\
         Build it with: cargo build --bin sashiko\n\
         Or specify its location in PATH."
    ))
}

fn print_local_review_results(result: &Value, input: &str) {
    let baseline = result["baseline"].as_str().unwrap_or("unknown");
    print_colored(Color::Cyan, "Local Review Results\n");
    println!("  Input:    {}", input);
    println!("  Baseline: {}", baseline);

    // Show patch application status
    if let Some(patches) = result.get("patches").and_then(|p| p.as_array()) {
        println!("\nPatch Application:");
        for p in patches {
            let idx = p["index"].as_i64().unwrap_or(0);
            let status = p["status"].as_str().unwrap_or("unknown");
            let method = p["method"].as_str().unwrap_or("");
            let color = match status {
                "applied" => Color::Green,
                "failed" | "error" => Color::Red,
                _ => Color::Yellow,
            };
            print!("  [{}] ", idx);
            print_colored(color, status);
            if !method.is_empty() {
                print!(" ({})", method);
            }
            println!();
            if let Some(err) = p.get("error").and_then(|e| e.as_str()) {
                print_colored(Color::Red, "      Error: ");
                println!("{}", err);
            }
        }
    }

    // Show error if present
    if let Some(err) = result.get("error").and_then(|e| e.as_str())
        && !err.is_empty()
    {
        println!();
        print_colored(Color::Red, "Error: ");
        println!("{}", err);
        return;
    }

    // Show review results
    if let Some(review) = result.get("review")
        && let Some(findings) = review.get("findings").and_then(|f| f.as_array())
    {
        let inline = result.get("inline_review").and_then(|s| s.as_str());
        println!();
        let num_patches = result
            .get("patches")
            .and_then(|p| p.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let mode = if num_patches > 1 {
            SummaryMode::Patchset
        } else {
            SummaryMode::Patch
        };
        if !print_findings_summary("Review Findings:", findings, inline, mode) {
            print_colored(Color::Green, "\nNo issues found.\n");
        }
    }

    // Show token usage
    let tokens_in = result["tokens_in"].as_u64().unwrap_or(0);
    let tokens_out = result["tokens_out"].as_u64().unwrap_or(0);
    let tokens_cached = result["tokens_cached"].as_u64().unwrap_or(0);
    if tokens_in > 0 || tokens_out > 0 {
        println!(
            "\nTokens: {} in / {} out / {} cached",
            tokens_in, tokens_out, tokens_cached
        );
    }
}

#[derive(Default, Clone, Copy, Debug)]
struct BugCounts {
    new: usize,
    preexisting: usize,
}

#[derive(Default, Debug)]
struct SeverityCounts {
    critical: BugCounts,
    high: BugCounts,
    medium: BugCounts,
    low: BugCounts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SummaryMode {
    Patch,
    Patchset,
}

/// Count finding severities from a findings JSON array.
fn count_severities(findings: &[Value]) -> SeverityCounts {
    let mut counts = SeverityCounts::default();
    for f in findings {
        if let Some(sev) = f.get("severity").and_then(|s| s.as_str()) {
            let preexisting = f
                .get("preexisting")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let entry = match sev.to_lowercase().as_str() {
                "critical" => &mut counts.critical,
                "high" => &mut counts.high,
                "medium" => &mut counts.medium,
                "low" => &mut counts.low,
                _ => continue,
            };
            if preexisting {
                entry.preexisting += 1;
            } else {
                entry.new += 1;
            }
        }
    }
    counts
}

/// Print a findings summary line with severity counts if any findings exist.
/// Returns true if findings were printed.
fn print_severity_count(label: &str, counts: BugCounts, color: Color, mode: SummaryMode) {
    print!("{}: ", label);
    print_colored(color, &counts.new.to_string());
    if matches!(mode, SummaryMode::Patch) && counts.preexisting > 0 {
        print!(" (");
        print_colored(color, &counts.preexisting.to_string());
        print!(")");
    }
}

/// Print a findings summary line with severity counts if any findings exist.
/// Returns true if findings were printed.
fn print_findings_summary(
    label: &str,
    findings: &[Value],
    inline_review: Option<&str>,
    mode: SummaryMode,
) -> bool {
    let findings_to_process = if matches!(mode, SummaryMode::Patchset) {
        findings
            .iter()
            .filter(|f| {
                !f.get("preexisting")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false)
            })
            .cloned()
            .collect::<Vec<Value>>()
    } else {
        findings.to_vec()
    };

    let counts = count_severities(&findings_to_process);
    let has_any_bugs = counts.critical.new > 0
        || counts.critical.preexisting > 0
        || counts.high.new > 0
        || counts.high.preexisting > 0
        || counts.medium.new > 0
        || counts.medium.preexisting > 0
        || counts.low.new > 0
        || counts.low.preexisting > 0;

    if !has_any_bugs {
        return false;
    }

    println!("{}", label);
    print_severity_count("Critical", counts.critical, Color::Red, mode);
    print!(" · ");
    print_severity_count("High", counts.high, Color::Red, mode);
    print!(" · ");
    print_severity_count("Medium", counts.medium, Color::Yellow, mode);
    print!(" · ");
    print_severity_count("Low", counts.low, Color::Cyan, mode);
    println!("\n");

    for f in &findings_to_process {
        let sev = f
            .get("severity")
            .and_then(|s| s.as_str())
            .unwrap_or("Unknown");
        let file = f.get("file").and_then(|s| s.as_str()).unwrap_or("");
        let line = f.get("line").and_then(|l| l.as_i64()).unwrap_or(0);
        let desc = f
            .get("problem_description")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        let fix = f
            .get("recommended_fix")
            .and_then(|s| s.as_str())
            .unwrap_or("");

        let color = match sev.to_lowercase().as_str() {
            "critical" | "high" => Color::Red,
            "medium" => Color::Yellow,
            "low" => Color::Cyan,
            _ => Color::White,
        };

        let location = if !file.is_empty() {
            format!("{}:{}: ", file, line)
        } else {
            "".to_string()
        };

        print_colored(color, &format!("  {}[{}] ", location, sev));
        println!("{}", desc);
        if !fix.is_empty() {
            println!("    Fix: {}", fix);
        }
    }
    println!();

    if let Some(inline) = inline_review
        && !inline.is_empty()
        && inline != "No issues found."
    {
        println!("{}", inline.trim());
    }
    println!();
    true
}

fn print_colored(color: Color, text: &str) {
    let choice = COLOR_CHOICE.get().copied().unwrap_or(ColorChoice::Auto);
    let mut stdout = StandardStream::stdout(choice);
    let _ = stdout.set_color(ColorSpec::new().set_fg(Some(color)));
    let _ = write!(&mut stdout, "{}", text);
    let _ = stdout.reset();
}

fn format_timestamp(ts: i64) -> String {
    if ts == 0 {
        return "-".to_string();
    }
    match Utc.timestamp_opt(ts, 0) {
        chrono::LocalResult::Single(dt) => {
            let local_dt: DateTime<Local> = DateTime::from(dt);
            local_dt.format("%Y-%m-%d %H:%M:%S").to_string()
        }
        _ => ts.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn server_commands_accept_the_gnome_profile() {
        let cli = Cli::try_parse_from(["sashiko-cli", "--project", "gnome", "status"]).unwrap();
        assert_eq!(cli.project, Some(ReviewProfile::Gnome));
    }

    #[test]
    fn test_format_subject_handles_multibyte_cutoff() {
        let subject = format!("{}🙂rest", "a".repeat(44));

        assert_eq!(format_subject(&subject), format!("{}...", "a".repeat(44)));
    }

    #[test]
    fn test_count_severities_mixed() {
        let findings = vec![
            json!({ "severity": "Critical", "preexisting": false }),
            json!({ "severity": "Critical", "preexisting": true }),
            json!({ "severity": "High", "preexisting": false }),
            json!({ "severity": "Medium", "preexisting": true }),
            json!({ "severity": "Low", "preexisting": false }),
            json!({ "severity": "Low", "preexisting": false }),
            json!({ "severity": "Unknown", "preexisting": false }), // Should be ignored
        ];

        let counts = count_severities(&findings);

        assert_eq!(counts.critical.new, 1);
        assert_eq!(counts.critical.preexisting, 1);
        assert_eq!(counts.high.new, 1);
        assert_eq!(counts.high.preexisting, 0);
        assert_eq!(counts.medium.new, 0);
        assert_eq!(counts.medium.preexisting, 1);
        assert_eq!(counts.low.new, 2);
        assert_eq!(counts.low.preexisting, 0);
    }

    #[test]
    fn test_count_severities_default_new() {
        let findings = vec![
            json!({ "severity": "High" }), // Missing preexisting should default to false (new)
        ];
        let counts = count_severities(&findings);
        assert_eq!(counts.high.new, 1);
        assert_eq!(counts.high.preexisting, 0);
    }

    #[test]
    fn test_review_has_new_issues_scenarios() {
        // 1. Empty review
        let r_empty = json!({});
        assert!(!review_has_new_issues(&r_empty));

        // 2. No issues found inline
        let r_clean_inline = json!({ "inline_review": "No issues found." });
        assert!(!review_has_new_issues(&r_clean_inline));

        // 3. Issues found inline, no output findings (fallback)
        let r_issues_inline = json!({ "inline_review": "Some issues." });
        assert!(review_has_new_issues(&r_issues_inline));

        // 4. Only preexisting findings in output
        let r_preexisting = json!({
            "inline_review": "Some issues.",
            "output": "{\"findings\": [{\"severity\": \"High\", \"preexisting\": true}]}"
        });
        assert!(!review_has_new_issues(&r_preexisting));

        // 5. Only new findings in output
        let r_new = json!({
            "inline_review": "Some issues.",
            "output": "{\"findings\": [{\"severity\": \"High\", \"preexisting\": false}]}"
        });
        assert!(review_has_new_issues(&r_new));

        // 6. Mixed findings in output
        let r_mixed = json!({
            "inline_review": "Some issues.",
            "output": "{\"findings\": [{\"severity\": \"High\", \"preexisting\": true}, {\"severity\": \"Low\", \"preexisting\": false}]}"
        });
        assert!(review_has_new_issues(&r_mixed));
    }

    #[test]
    fn test_cli_bugs_and_token_subcommand_parsing() {
        let parsed = Cli::try_parse_from([
            "sashiko-cli",
            "--token",
            "jwt-token",
            "bugs",
            "list",
            "--subsystem",
            "BTRFS FILE SYSTEM",
            "--severity",
            "high",
        ])
        .unwrap();
        assert_eq!(parsed.token.as_deref(), Some("jwt-token"));
        assert!(matches!(
            parsed.command,
            Commands::Bugs {
                action: BugCommands::List { .. }
            }
        ));

        let show = Cli::try_parse_from(["sashiko-cli", "bugs", "show", "42"]).unwrap();
        assert!(matches!(
            show.command,
            Commands::Bugs {
                action: BugCommands::Show { ref id }
            } if id == "42"
        ));
        assert_eq!(bug_query_param("42"), ("id", "42".to_string()));

        let show_bugid = Cli::try_parse_from([
            "sashiko-cli",
            "bugs",
            "show",
            "linux-123e4567-e89b-12d3-a456-426614174000",
        ])
        .unwrap();
        assert!(matches!(
            show_bugid.command,
            Commands::Bugs {
                action: BugCommands::Show { ref id }
            } if id == "linux-123e4567-e89b-12d3-a456-426614174000"
        ));
        assert_eq!(
            bug_query_param("linux-123e4567-e89b-12d3-a456-426614174000"),
            (
                "bugid",
                "linux-123e4567-e89b-12d3-a456-426614174000".to_string()
            )
        );

        let action_bugid = Cli::try_parse_from([
            "sashiko-cli",
            "bugs",
            "action",
            "linux-123e4567-e89b-12d3-a456-426614174000",
            "--action",
            "mark_duplicate",
            "--duplicate-of",
            "linux-00000000-0000-0000-0000-000000000001",
        ])
        .unwrap();
        assert!(matches!(
            action_bugid.command,
            Commands::Bugs {
                action: BugCommands::Action {
                    ref id,
                    duplicate_of: Some(ref dup),
                    ..
                }
            } if id == "linux-123e4567-e89b-12d3-a456-426614174000"
                && dup == "linux-00000000-0000-0000-0000-000000000001"
        ));

        let comment_kind_action = Cli::try_parse_from([
            "sashiko-cli",
            "--url",
            "https://sashiko.dev",
            "bugs",
            "action",
            "linux-123e4567-e89b-12d3-a456-426614174000",
            "--action",
            "comment",
            "--kind",
            "reproducer",
            "--comment-file",
            "repro.c",
        ])
        .unwrap();
        assert_eq!(
            comment_kind_action.server.as_deref(),
            Some("https://sashiko.dev")
        );
        assert!(matches!(
            comment_kind_action.command,
            Commands::Bugs {
                action: BugCommands::Action {
                    ref id,
                    ref action,
                    kind: Some(ref kind),
                    comment_file: Some(ref path),
                    ..
                }
            } if id == "linux-123e4567-e89b-12d3-a456-426614174000"
                && action == "comment"
                && kind == "reproducer"
                && path == "repro.c"
        ));

        assert!(
            Cli::try_parse_from([
                "sashiko-cli",
                "bugs",
                "action",
                "linux-123e4567-e89b-12d3-a456-426614174000",
                "--action",
                "comment",
                "--comment",
                "inline",
                "--comment-file",
                "repro.c",
            ])
            .is_err()
        );

        let sec_list = Cli::try_parse_from([
            "sashiko-cli",
            "bugs",
            "list",
            "--min-security-score",
            "7.0",
            "--security-class",
            "vulnerability",
            "--sort-by",
            "security_score",
            "--sort-order",
            "desc",
        ])
        .unwrap();
        assert!(matches!(
            sec_list.command,
            Commands::Bugs {
                action: BugCommands::List {
                    min_security_score: Some(ref score),
                    security_class: Some(ref cls),
                    sort_by: Some(ref sb),
                    sort_order: Some(ref so),
                    ..
                }
            } if score == "7.0"
                && cls == "vulnerability"
                && sb == "security_score"
                && so == "desc"
        ));

        let eval_sec_action = Cli::try_parse_from([
            "sashiko-cli",
            "bugs",
            "action",
            "linux-123e4567-e89b-12d3-a456-426614174000",
            "--action",
            "evaluate_security",
            "--comment",
            "Updated threat model",
        ])
        .unwrap();
        assert!(matches!(
            eval_sec_action.command,
            Commands::Bugs {
                action: BugCommands::Action {
                    ref action,
                    comment: Some(ref reason),
                    ..
                }
            } if action == "evaluate_security" && reason == "Updated threat model"
        ));

        assert_eq!(
            format_bug_security_badge(&json!({
                "security_class": "vulnerability",
                "security_rating": "Critical",
                "security_score": 9.3
            })),
            "Critical 9.3"
        );
        assert_eq!(
            format_bug_security_badge(&json!({ "security_class": "not_security" })),
            "Not Security"
        );
        assert_eq!(
            format_bug_security_detail(&json!({
                "security_class": "vulnerability",
                "security_rating": "High",
                "security_score": 8.5,
                "cvss_vector": "CVSS:4.0/AV:L/AC:L/AT:N/PR:L/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N",
                "security_summary": "Local privilege escalation.",
                "security_eval_requested": true
            }))
            .as_deref(),
            Some(
                "High (8.5/10.0, CVSS:4.0/AV:L/AC:L/AT:N/PR:L/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N) [re-evaluation queued] — Local privilege escalation."
            )
        );

        let token_cmd = Cli::try_parse_from([
            "sashiko-cli",
            "token",
            "create",
            "--access",
            "comment",
            "--days",
            "14",
        ])
        .unwrap();
        assert!(matches!(
            token_cmd.command,
            Commands::Token {
                action: TokenCommands::Create { days: 14, .. }
            }
        ));

        let local_cmd = Cli::try_parse_from(["sashiko-cli", "local", "HEAD~1..HEAD", "--agent"])
            .expect("local --agent should parse");
        assert!(matches!(
            local_cmd.command,
            Commands::Local {
                ref input,
                agent: true,
                ..
            } if input == "HEAD~1..HEAD"
        ));

        let cmd = <Cli as clap::CommandFactory>::command();
        let token_arg = cmd.get_arguments().find(|a| a.get_id() == "token").unwrap();
        assert!(token_arg.is_hide_env_values_set());
    }

    #[test]
    fn test_prepare_mbox_payload_with_non_utf8_reply_preserves_boundaries() {
        let mbox_raw = b"From mboxrd@z Thu Jan  1 00:00:00 1970\n\
Subject: [PATCH 1/2] Test first patch\n\
Message-ID: <p1@example.com>\n\
\n\
diff --git a/f b/f\n\
--- a/f\n\
+++ b/f\n\
@@ -1 +1 @@\n\
-a\n\
++b\n\
From mboxrd@z Thu Jan  1 00:00:00 1970\n\
Subject: Re: [PATCH 1/2] Test first patch\n\
Message-ID: <r1@example.com>\n\
\n\
Reviewed-by: TEST\xe7TEST <test@example.com>\n\
From mboxrd@z Thu Jan  1 00:00:00 1970\n\
Subject: [PATCH 2/2] Second patch\n\
Message-ID: <p2@example.com>\n\
\n\
diff --git a/f2 b/f2\n\
--- a/f2\n\
+++ b/f2\n\
@@ -1 +1 @@\n\
-x\n\
++y\n";

        let result = prepare_mbox_payload(mbox_raw.to_vec()).expect("should succeed");
        // Verify it contains U+FFFD for the non-UTF-8 reply author
        assert!(result.contains("TEST\u{FFFD}TEST"));

        // Verify that the server's split_mbox sees all 3 distinct messages
        let server_msgs = split_mbox(result.as_bytes());
        assert_eq!(server_msgs.len(), 3);
    }

    #[test]
    fn test_prepare_mbox_payload_rejects_non_utf8_patch() {
        let mbox_raw = b"From mboxrd@z Thu Jan  1 00:00:00 1970\n\
Subject: [PATCH] Patch with bad byte\n\
Message-ID: <p1@example.com>\n\
\n\
diff --git a/f b/f\n\
--- a/f\n\
+++ b/f\n\
@@ -1 +1 @@\n\
-bad\xe7\n\
++good\n";

        let err = prepare_mbox_payload(mbox_raw.to_vec()).unwrap_err();
        assert!(err.to_string().contains("contains invalid non-UTF-8 bytes"));
    }
}
