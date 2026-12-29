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

use crate::db::Database;
use crate::events::{Event, IngestTracker, MessageSource};
pub use crate::mbox::{is_mbox_separator, split_mbox};
use crate::nntp::NntpClient;
use crate::settings::Settings;
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::Sender;
use tokio::time::{Duration, sleep};
use tracing::{debug, error, info, warn};

const LORE_MANIFEST_URL: &str = "https://lore.kernel.org/manifest.js.gz";
/// The manifest is a few MiB compressed; anything larger is not lore.
const MAX_MANIFEST_DOWNLOAD: usize = 64 * 1024 * 1024;
/// Caps the inflated manifest so a hostile response cannot exhaust memory.
const MAX_MANIFEST_DECOMPRESSED: usize = 256 * 1024 * 1024;
const MANIFEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// One client serves every tracked list so bootstrap reuses connections.
static MANIFEST_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn manifest_http_client() -> Result<&'static reqwest::Client> {
    if let Some(client) = MANIFEST_HTTP_CLIENT.get() {
        return Ok(client);
    }

    let client = reqwest::Client::builder()
        .connect_timeout(MANIFEST_CONNECT_TIMEOUT)
        .timeout(MANIFEST_FETCH_TIMEOUT)
        .build()
        .context("failed to build lore manifest HTTP client")?;
    Ok(MANIFEST_HTTP_CLIENT.get_or_init(|| client))
}

/// Downloads the compressed lore manifest with a bounded size and deadline.
async fn fetch_lore_manifest() -> Result<Vec<u8>> {
    let mut response = manifest_http_client()?
        .get(LORE_MANIFEST_URL)
        .send()
        .await
        .context("failed to fetch lore manifest")?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("lore manifest returned HTTP {status}"));
    }

    let mut compressed = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed to download lore manifest")?
    {
        if compressed.len() + chunk.len() > MAX_MANIFEST_DOWNLOAD {
            return Err(anyhow!(
                "lore manifest exceeds the {MAX_MANIFEST_DOWNLOAD} byte download limit"
            ));
        }
        compressed.extend_from_slice(&chunk);
    }
    Ok(compressed)
}

/// Inflates a gzipped manifest and parses it, refusing oversized output.
fn decode_manifest(compressed: &[u8]) -> Result<Value> {
    use std::io::Read as _;

    let decoder = flate2::read::GzDecoder::new(compressed);
    let mut limited = decoder.take((MAX_MANIFEST_DECOMPRESSED + 1) as u64);
    let mut raw = Vec::new();
    limited
        .read_to_end(&mut raw)
        .context("failed to decompress lore manifest")?;
    if raw.len() > MAX_MANIFEST_DECOMPRESSED {
        return Err(anyhow!(
            "decompressed lore manifest exceeds the {MAX_MANIFEST_DECOMPRESSED} byte limit"
        ));
    }
    serde_json::from_slice(&raw).context("failed to parse lore manifest")
}

/// Lists the git epochs the manifest advertises for a list, newest first,
/// falling back to 0.git when the manifest does not mention the list.
fn parse_epoch_urls(list_id: &str, manifest: &Value) -> Result<Vec<(i32, String)>> {
    let map = manifest
        .as_object()
        .ok_or_else(|| anyhow!("Manifest is not a JSON object"))?;

    let mut epochs = Vec::new();
    let prefix = format!("/{}/git/", list_id);

    for key in map.keys() {
        if let Some(suffix) = key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".git"))
            && let Ok(epoch) = suffix.parse::<i32>()
        {
            epochs.push((epoch, format!("https://lore.kernel.org{}", key)));
        }
    }

    epochs.sort_by_key(|b| std::cmp::Reverse(b.0)); // Descending order

    if epochs.is_empty() {
        warn!(
            "Could not find any epochs for {}, defaulting to 0.git",
            list_id
        );
        epochs.push((0, format!("https://lore.kernel.org/{}/0.git", list_id)));
    }

    Ok(epochs)
}

/// Builds the shallow bare clone of a public-inbox epoch.
///
/// The URL comes from a remote manifest, so the transport is pinned to
/// the protocols every other network-facing git call allows; left to
/// git's defaults, helper schemes such as ext:: run a command.
fn bootstrap_clone_command(url: &str, path: &std::path::Path, n: usize) -> Command {
    let mut cmd = crate::git_cmd::detached_async();
    cmd.args(crate::git_ops::GIT_PROTOCOL_RESTRICTIONS)
        .arg("clone")
        .arg("--bare")
        .arg(format!("--depth={}", n))
        .arg(url)
        .arg(path);
    cmd
}

/// Builds the shallow fetch of every head of an existing epoch clone.
///
/// The origin URL is stored repository configuration, so the same
/// protocol pinning as the clone applies.
fn bootstrap_fetch_command(path: &std::path::Path, n: usize) -> Command {
    let mut cmd = crate::git_cmd::in_dir_async(path);
    cmd.args(crate::git_ops::GIT_PROTOCOL_RESTRICTIONS)
        .arg("-c")
        .arg("safe.bareRepository=all")
        .arg("fetch")
        .arg(format!("--depth={}", n))
        .arg("origin")
        .arg("+refs/heads/*:refs/heads/*"); // Fetch all heads
    cmd
}
pub struct Ingestor {
    settings: Settings,
    db: Arc<Database>,
    sender: Sender<Event>,
    download: Option<usize>,
    nntp_enabled: bool,
}

impl Ingestor {
    pub fn new(
        settings: Settings,
        db: Arc<Database>,
        sender: Sender<Event>,
        download: Option<usize>,
        nntp_enabled: bool,
    ) -> Self {
        Self {
            settings,
            db,
            sender,
            download,
            nntp_enabled,
        }
    }

    /// Moves the high-water mark up to whatever the pipeline confirms it
    /// stored, and returns where it ended up.
    ///
    /// Waiting for the pipeline to go quiet is what makes the mark meaningful:
    /// until then an article is only in memory, and a mark that has already
    /// passed it means nothing will ever fetch it again. Each group owns its
    /// own [`IngestTracker`] so concurrent group workers never mix article
    /// numbers or wait on another group's receipts.
    async fn commit_article_mark(
        &self,
        tracker: &IngestTracker,
        group: &str,
        committed: u64,
        handed_off_up_to: u64,
    ) -> Result<u64> {
        tracker.wait_until_quiet().await;
        let safe = tracker.take_safe_mark(handed_off_up_to).max(committed);
        if safe < handed_off_up_to {
            warn!(
                "Group {}: holding the high-water mark at {} instead of {} because articles above it were not stored",
                group, safe, handed_off_up_to
            );
        }
        self.db.update_last_article_num(group, safe).await?;
        Ok(safe)
    }

    async fn get_tracked_groups(&self) -> Result<Vec<(String, String)>> {
        if self.settings.mailing_lists.track.is_empty() {
            let policy = crate::email_policy::EmailPolicyConfig::load_async(
                &self.settings.review.email_policy_path,
            )
            .await?;
            return Ok(policy.tracked_nntp_groups());
        }

        let needs_dynamic_resolution = self.settings.mailing_lists.track.iter().any(|entry| {
            !entry.contains(':')
                && !entry.contains('@')
                && !entry.contains('.')
                && entry != "linux-mm"
        });

        let mut available_groups: Option<Vec<String>> = None;
        if needs_dynamic_resolution {
            match NntpClient::connect(
                &self.settings.nntp.server,
                self.settings.nntp.port,
                self.settings.nntp.tls,
            )
            .await
            {
                Ok(mut client) => match client.list().await {
                    Ok(list) => available_groups = Some(list),
                    Err(e) => {
                        warn!(
                            "Failed to fetch NNTP group list for dynamic resolution: {}",
                            e
                        );
                    }
                },
                Err(e) => {
                    warn!("Failed to connect to NNTP for dynamic resolution: {}", e);
                }
            }

            if available_groups.is_none()
                && let Ok(existing) = self.db.get_mailing_lists().await
                && !existing.is_empty()
            {
                available_groups = Some(existing.into_iter().map(|(_, group)| group).collect());
            }
        }

        let groups = self
            .settings
            .mailing_lists
            .track
            .iter()
            .map(|entry| resolve_tracked_group(entry, available_groups.as_deref()))
            .collect();
        Ok(groups)
    }

    pub async fn run(&self) -> Result<()> {
        if let Some(n) = self.download {
            info!(
                "Bootstrap requested: downloading/ingesting last {} messages from git archive",
                n
            );
            if let Err(e) = self.run_git_bootstrap(n).await {
                error!("Git bootstrap failed: {}", e);
            }
        }

        if self.nntp_enabled {
            self.run_nntp().await?;
        } else {
            info!("Live tracking disabled (default). Use --track to enable.");
        }

        Ok(())
    }

    async fn run_git_bootstrap(&self, limit: usize) -> Result<()> {
        let groups = self.get_tracked_groups().await?;
        if groups.is_empty() {
            return Ok(());
        }

        // Split the total limit evenly across groups (ceiling division)
        let limit_per_group = limit.div_ceil(groups.len());

        for (name, group) in groups {
            let mut group_remaining = limit_per_group;

            match self.resolve_git_info(&group).await {
                Ok((epochs, base_path)) => {
                    let mut ensured = false;
                    for (epoch, url) in epochs {
                        if group_remaining == 0 {
                            break;
                        }

                        let epoch_path = base_path.join(epoch.to_string());
                        info!(
                            "Bootstrapping group {} epoch {} from {} to {:?}",
                            group,
                            epoch,
                            crate::utils::redact_secret(&url),
                            epoch_path
                        );

                        if let Err(e) = self
                            .bootstrap_repo(&url, &epoch_path, group_remaining)
                            .await
                        {
                            error!("Failed to bootstrap group {} epoch {}: {}", group, epoch, e);
                            continue;
                        }
                        if !ensured {
                            if let Err(e) = self.db.ensure_mailing_list(&name, &group).await {
                                error!("Failed to ensure mailing list {} exists: {}", group, e);
                            }
                            ensured = true;
                        }
                        match self
                            .ingest_git_objects(&group, &epoch_path, Some(group_remaining))
                            .await
                        {
                            Ok(count) => {
                                info!("Ingested {} messages from epoch {}", count, epoch);
                                group_remaining = group_remaining.saturating_sub(count);
                            }
                            Err(e) => {
                                error!(
                                    "Failed to ingest objects for group {} epoch {}: {}",
                                    group, epoch, e
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Failed to resolve git info for group {}: {}", group, e);
                }
            }
        }
        Ok(())
    }

    async fn resolve_git_info(
        &self,
        group: &str,
    ) -> Result<(Vec<(i32, String)>, std::path::PathBuf)> {
        // Dynamic path: archives/<group_name>
        let path = std::path::PathBuf::from("archives").join(group);

        // Dynamic URL heuristic
        // org.kernel.vger.linux-kernel -> lkml
        // org.kernel.vger.netdev -> netdev
        // etc.
        let list_id = if group == "org.kernel.vger.linux-kernel" {
            "lkml"
        } else {
            group.split('.').next_back().unwrap_or(group)
        };

        let epochs = self.find_epoch_urls(list_id).await?;

        Ok((epochs, path))
    }

    async fn find_epoch_urls(&self, list_id: &str) -> Result<Vec<(i32, String)>> {
        debug!("Fetching manifest to find epochs for {}", list_id);

        // An in-process fetch is dropped together with the task that awaits
        // it, so cancellation cannot leave a shell pipeline running.
        let compressed = fetch_lore_manifest().await?;
        let manifest = tokio::task::spawn_blocking(move || decode_manifest(&compressed))
            .await
            .context("lore manifest decompression task failed")??;
        let epochs = parse_epoch_urls(list_id, &manifest)?;

        debug!("Found {} epochs for {}", epochs.len(), list_id);
        Ok(epochs)
    }

    async fn bootstrap_repo(&self, url: &str, path: &std::path::Path, n: usize) -> Result<()> {
        let redacted_url = crate::utils::redact_secret(url);
        // 1. Ensure repo exists
        if !path.exists() {
            info!(
                "Cloning archive from {} to {:?} with depth {}",
                redacted_url, path, n
            );
            // Parent directory must exist
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }

            let output = bootstrap_clone_command(url, path, n).output().await?;

            if !output.status.success() {
                return Err(anyhow!(
                    "Git clone failed: {}",
                    crate::utils::redact_secret(String::from_utf8_lossy(&output.stderr).trim())
                ));
            }
        } else {
            // Repo exists, ensure remote is correct then fetch
            let remote_output = crate::git_cmd::in_dir_async(path)
                .arg("-c")
                .arg("safe.bareRepository=all")
                .arg("remote")
                .arg("get-url")
                .arg("origin")
                .output()
                .await?;

            if remote_output.status.success() {
                let current_url = String::from_utf8_lossy(&remote_output.stdout)
                    .trim()
                    .to_string();
                if current_url != url {
                    info!(
                        "Updating remote origin from {} to {}",
                        crate::utils::redact_secret(&current_url),
                        redacted_url
                    );
                    let set_url_output = crate::git_cmd::in_dir_async(path)
                        .arg("-c")
                        .arg("safe.bareRepository=all")
                        .arg("remote")
                        .arg("set-url")
                        .arg("origin")
                        .arg(url)
                        .output()
                        .await?;

                    if !set_url_output.status.success() {
                        warn!(
                            "Failed to update remote url: {}",
                            crate::utils::redact_secret(
                                String::from_utf8_lossy(&set_url_output.stderr).trim()
                            )
                        );
                    }
                }
            }

            debug!("Fetching latest changes in {:?} with depth {}", path, n);
            let output = bootstrap_fetch_command(path, n).output().await?;

            if !output.status.success() {
                // Warn but continue, maybe we are offline
                warn!(
                    "Git fetch failed: {}",
                    crate::utils::redact_secret(String::from_utf8_lossy(&output.stderr).trim())
                );
            }
        }
        Ok(())
    }
    async fn run_nntp(&self) -> Result<()> {
        let groups = self.get_tracked_groups().await?;
        info!("Starting NNTP Ingestor for groups: {:?}", groups);

        loop {
            if let Err(e) = self.process_nntp_cycle().await {
                error!("NNTP Ingestion cycle failed: {}", e);
            }
            sleep(Duration::from_secs(60)).await;
        }
    }

    async fn ensure_nntp_client(
        &self,
        client: &mut Option<NntpClient>,
        consecutive_failures: &mut usize,
    ) -> Result<bool> {
        const MAX_CONSECUTIVE_CONNECT_FAILURES: usize = 3;

        if client.as_ref().is_some_and(NntpClient::is_connected) {
            return Ok(true);
        }
        *client = None;

        match NntpClient::connect(
            &self.settings.nntp.server,
            self.settings.nntp.port,
            self.settings.nntp.tls,
        )
        .await
        {
            Ok(connected) => {
                *consecutive_failures = 0;
                *client = Some(connected);
                Ok(true)
            }
            Err(e) => {
                *consecutive_failures += 1;
                if *consecutive_failures >= MAX_CONSECUTIVE_CONNECT_FAILURES {
                    return Err(anyhow!(
                        "Aborting NNTP cycle after {} consecutive connection failures: {}",
                        *consecutive_failures,
                        e
                    ));
                }
                warn!(
                    "NNTP reconnect failed (attempt {}/{}): {}",
                    *consecutive_failures, MAX_CONSECUTIVE_CONNECT_FAILURES, e
                );
                Ok(false)
            }
        }
    }

    async fn run_nntp_worker(
        &self,
        queue: &tokio::sync::Mutex<std::collections::VecDeque<(String, String)>>,
        lag_total: &std::sync::atomic::AtomicU64,
        lag_max: &std::sync::atomic::AtomicU64,
    ) -> Result<()> {
        let mut client: Option<NntpClient> = None;
        let mut consecutive_connect_failures = 0usize;

        let pop_next = || async { queue.lock().await.pop_front() };
        'groups: while let Some((name, group_name)) = pop_next().await {
            if !self
                .ensure_nntp_client(&mut client, &mut consecutive_connect_failures)
                .await?
            {
                continue;
            }
            let active_client = client.as_mut().expect("checked connected above");
            let group_name = &group_name;

            let info = match active_client.group(group_name).await {
                Ok(i) => i,
                Err(e) => {
                    error!("Failed to select group {}: {}", group_name, e);
                    continue;
                }
            };
            self.db.ensure_mailing_list(&name, group_name).await?;
            let last_known = self.db.get_last_article_num(group_name).await?;

            debug!(
                "Group {}: estimated count={}, low={}, high={}, last_known={}",
                group_name, info.number, info.low, info.high, last_known
            );

            let mut current = last_known;
            if current == 0 && info.high > 0 {
                // Initialize with a safe overlap window (e.g. 4000 messages ~ 1 day for LKML)
                // This ensures we catch up if git archive is slightly stale.
                let overlap = if self.download.is_some() {
                    // If we just bootstrapped from git, we are likely close to the tip.
                    // We only need a small overlap to cover the lag between git mirror and NNTP.
                    100
                } else {
                    4000
                };
                current = info.high.saturating_sub(overlap);
                self.db.update_last_article_num(group_name, current).await?;
                debug!(
                    "Initialized high-water mark to {} (overlap window: {})",
                    current, overlap
                );
            } else if current > info.high {
                if info.high == 0 {
                    warn!(
                        "Group {}: server tip is 0 (possible spool logic error); ignoring high-water mark clamp to prevent mass re-ingestion",
                        group_name
                    );
                } else {
                    warn!(
                        "Group {}: high-water mark {} is ahead of server tip {}; resetting to tip with overlap",
                        group_name, current, info.high
                    );
                    let overlap = 100;
                    current = info.high.saturating_sub(overlap);
                    self.db.update_last_article_num(group_name, current).await?;
                }
            }

            // The mark stays where it is until the articles behind it are
            // stored. It is committed in batches because each commit has to
            // wait for the pipeline to drain, and a crash mid-batch only costs
            // a refetch of that batch.
            const MARK_COMMIT_BATCH: u64 = 100;
            let tracker = IngestTracker::new();
            let mut committed = current;
            let mut handed_off = current;

            // Fetch ALL pending messages
            while current < info.high {
                let next_id = current + 1;
                match active_client.article(&next_id.to_string()).await {
                    Ok(lines) => {
                        self.sender
                            .send(Event::ArticleFetched {
                                group: group_name.clone(),
                                article_id: next_id.to_string(),
                                source: MessageSource::Nntp,
                                content: lines,
                                raw: None,
                                baseline: None,
                                receipt: Some(tracker.issue(next_id)),
                            })
                            .await?;
                        handed_off = next_id;
                        current = next_id;
                        if handed_off.saturating_sub(committed) >= MARK_COMMIT_BATCH {
                            committed = self
                                .commit_article_mark(&tracker, group_name, committed, handed_off)
                                .await?;
                            if committed < handed_off {
                                let group_lag = info.high.saturating_sub(committed);
                                lag_total
                                    .fetch_add(group_lag, std::sync::atomic::Ordering::Relaxed);
                                lag_max.fetch_max(group_lag, std::sync::atomic::Ordering::Relaxed);
                                // The tracker consumed this batch's loss record.
                                // Refetch from the saved mark next cycle before
                                // another batch or final flush can pass the gap.
                                continue 'groups;
                            }
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        // 423 is "No such article number in this group"
                        if msg.contains("423") {
                            if next_id >= info.high {
                                debug!(
                                    "Article {} missing (423) at tip for group {}, retrying later",
                                    next_id, group_name
                                );
                                break;
                            } else {
                                warn!("Article {} missing (423) below tip, skipping", next_id);
                                // Nothing was handed downstream, so there is
                                // nothing to confirm: the article does not
                                // exist and never will.
                                handed_off = next_id;
                                current = next_id;
                            }
                        } else {
                            error!("Failed to fetch article {}: {}", next_id, e);
                            break; // Reconnect lazily on the next group if the socket closed.
                        }
                    }
                }
            }

            if handed_off > committed {
                committed = self
                    .commit_article_mark(&tracker, group_name, committed, handed_off)
                    .await?;
            }
            let group_lag = info.high.saturating_sub(committed);
            lag_total.fetch_add(group_lag, std::sync::atomic::Ordering::Relaxed);
            lag_max.fetch_max(group_lag, std::sync::atomic::Ordering::Relaxed);
        }

        if let Some(mut active_client) = client
            && let Err(e) = active_client.quit().await
        {
            debug!("NNTP QUIT at cycle end failed: {}", e);
        }
        Ok(())
    }

    async fn process_nntp_cycle(&self) -> Result<()> {
        let groups = self.get_tracked_groups().await?;
        if groups.is_empty() {
            crate::metrics::set_nntp_lag(0, 0);
            return Ok(());
        }

        let worker_count = self.settings.nntp.concurrency.max(1).min(groups.len());
        let queue = tokio::sync::Mutex::new(std::collections::VecDeque::from(groups));
        let lag_total = std::sync::atomic::AtomicU64::new(0);
        let lag_max = std::sync::atomic::AtomicU64::new(0);
        let results = futures_util::future::join_all(
            (0..worker_count).map(|_| self.run_nntp_worker(&queue, &lag_total, &lag_max)),
        )
        .await;

        let mut first_err: Option<anyhow::Error> = None;
        for res in results {
            if let Err(e) = res
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        crate::metrics::set_nntp_lag(
            lag_total.load(std::sync::atomic::Ordering::Relaxed),
            lag_max.load(std::sync::atomic::Ordering::Relaxed),
        );
        Ok(())
    }

    async fn ingest_git_objects(
        &self,
        group_name: &str,
        path: &std::path::Path,
        limit: Option<usize>,
    ) -> Result<usize> {
        info!("Starting Git Ingestion from {:?}", path);

        // 1. Start git rev-list (Producer)
        debug!("Starting object enumeration...");
        let mut rev_list_cmd = crate::git_cmd::in_dir_async(path);
        rev_list_cmd
            .arg("-c")
            .arg("safe.bareRepository=all")
            .arg("rev-list")
            .arg("--all")
            .arg("--objects");

        if let Some(n) = limit {
            rev_list_cmd.arg(format!("--max-count={}", n));
        }

        // IMPORTANT: kill_on_drop ensure process is killed if the future is cancelled (Ctrl-C)
        rev_list_cmd.kill_on_drop(true);
        rev_list_cmd.stdout(Stdio::piped());

        let mut rev_list_child = rev_list_cmd.spawn()?;
        let rev_list_stdout = rev_list_child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to open stdout for git rev-list"))?;
        let mut rev_list_reader = BufReader::new(rev_list_stdout).lines();

        // 2. Start git cat-file --batch (Consumer)
        let mut cat_file_cmd = crate::git_cmd::in_dir_async(path);
        cat_file_cmd
            .arg("-c")
            .arg("safe.bareRepository=all")
            .arg("cat-file")
            .arg("--batch")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true); // Ensure cleanup

        let mut cat_file_child = cat_file_cmd.spawn()?;
        let mut cat_stdin = cat_file_child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Failed to open stdin for git cat-file"))?;
        let cat_stdout = cat_file_child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to open stdout for git cat-file"))?;
        let mut cat_reader = BufReader::new(cat_stdout);

        let mut count = 0;
        let mut processed_blobs = 0;

        // 3. Stream: rev-list -> cat-file -> application
        while let Ok(Some(line)) = rev_list_reader.next_line().await {
            let hash = line
                .split_whitespace()
                .next()
                .ok_or_else(|| anyhow!("Invalid rev-list output: {}", line))?;

            // Write SHA to cat-file
            cat_stdin
                .write_all(format!("{}\n", hash).as_bytes())
                .await?;
            cat_stdin.flush().await?;

            // Read header: <sha> <type> <size>
            let mut header = String::new();
            if cat_reader.read_line(&mut header).await? == 0 {
                break; // Unexpected EOF from cat-file
            }

            let parts: Vec<&str> = header.split_whitespace().collect();
            if parts.len() < 3 {
                warn!("Invalid batch header for {}: {}", hash, header);
                continue;
            }

            let obj_type = parts[1];
            let size: usize = parts[2].parse().unwrap_or(0);

            // Read content + newline
            let mut content = vec![0u8; size];
            cat_reader.read_exact(&mut content).await?;

            // Consume the trailing newline that --batch outputs
            let mut newline = [0u8; 1];
            cat_reader.read_exact(&mut newline).await?;

            if obj_type == "blob" {
                // We provide raw content, so 'content' field is ignored by the parser.
                // We pass an empty vector to avoid expensive UTF-8 validation and allocation.
                self.sender
                    .send(Event::ArticleFetched {
                        group: group_name.to_string(),
                        article_id: hash.to_string(),
                        source: MessageSource::GitArchive,
                        content: Vec::new(),
                        raw: Some(content),
                        baseline: None,
                        // The archive keeps the blob, so a crash here costs
                        // nothing more than reading it again.
                        receipt: None,
                    })
                    .await?;

                processed_blobs += 1;
                if processed_blobs % 1000 == 0 {
                    debug!("Processed {} blobs", processed_blobs);
                }
            }

            count += 1;
        }

        info!(
            "Git ingestion completed. Scanned {} objects, processed {} blobs.",
            count, processed_blobs
        );
        Ok(processed_blobs)
    }
}

pub fn resolve_tracked_group(entry: &str, available_groups: Option<&[String]>) -> (String, String) {
    if let Some((name, group)) = entry.split_once(':') {
        (name.to_string(), group.to_string())
    } else if entry.contains('@') {
        let group = crate::email_policy::derive_nntp_group(entry);
        let name = group.split('.').next_back().unwrap_or(entry).to_string();
        (name, group)
    } else if entry.contains('.') {
        (entry.to_string(), entry.to_string())
    } else {
        // Alias normalization before resolution
        let normalized_entry = match entry {
            "linux-rt" => "linux-rt-devel",
            "linux-target" => "target-devel",
            other => other,
        };

        let mut resolved_group = None;

        // Special case hardcoded mapping
        if normalized_entry == "linux-mm" {
            resolved_group = Some("org.kvack.linux-mm".to_string());
        } else if let Some(list) = available_groups {
            let suffix = format!(".{}", normalized_entry);
            if let Some(found) = list
                .iter()
                .find(|g| g.as_str() == normalized_entry || g.ends_with(&suffix))
            {
                debug!(
                    "Dynamically resolved short name '{}' to NNTP group '{}'",
                    entry, found
                );
                resolved_group = Some(found.clone());
            }
        }

        // Fallback to old vger default if resolution failed
        let group = resolved_group.unwrap_or_else(|| {
            let fallback = format!("org.kernel.vger.{}", normalized_entry);
            warn!(
                "Could not dynamically resolve NNTP group for '{}', falling back to '{}'",
                entry, fallback
            );
            fallback
        });

        (entry.to_string(), group)
    }
}
pub fn extract_message_id(raw_bytes: &[u8]) -> String {
    let raw_str = String::from_utf8_lossy(raw_bytes);
    for line in raw_str.lines() {
        if line.to_lowercase().starts_with("message-id:") {
            let val = line.split_once(':').map(|x| x.1).unwrap_or("").trim();
            // Remove brackets
            let clean = val.trim_start_matches('<').trim_end_matches('>');
            if !clean.is_empty() {
                return clean.to_string();
            }
        }
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gzip(raw: &[u8]) -> Vec<u8> {
        use std::io::Write;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(raw).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn parse_epoch_urls_sorts_epochs_newest_first() {
        let manifest = serde_json::json!({
            "/lkml/git/0.git": {},
            "/lkml/git/2.git": {},
            "/lkml/git/10.git": {},
            "/lkml/git/1.git": {},
        });
        let epochs = parse_epoch_urls("lkml", &manifest).unwrap();
        assert_eq!(
            epochs,
            vec![
                (10, "https://lore.kernel.org/lkml/git/10.git".to_string()),
                (2, "https://lore.kernel.org/lkml/git/2.git".to_string()),
                (1, "https://lore.kernel.org/lkml/git/1.git".to_string()),
                (0, "https://lore.kernel.org/lkml/git/0.git".to_string()),
            ]
        );
    }

    #[test]
    fn parse_epoch_urls_ignores_other_lists_and_malformed_keys() {
        let manifest = serde_json::json!({
            "/netdev/git/0.git": {},
            "/netdev/git/1.git": {},
            "/lkml/git/0.git": {},
            "/netdev-stable/git/0.git": {},
            "/netdev/git/latest.git": {},
            "/netdev/git/2": {},
            "/netdev/0.git": {},
        });
        let epochs = parse_epoch_urls("netdev", &manifest).unwrap();
        assert_eq!(
            epochs,
            vec![
                (1, "https://lore.kernel.org/netdev/git/1.git".to_string()),
                (0, "https://lore.kernel.org/netdev/git/0.git".to_string()),
            ]
        );
    }

    #[test]
    fn parse_epoch_urls_defaults_to_epoch_zero_when_list_is_missing() {
        let epochs = parse_epoch_urls("netdev", &serde_json::json!({})).unwrap();
        assert_eq!(
            epochs,
            vec![(0, "https://lore.kernel.org/netdev/0.git".to_string())]
        );
    }

    #[test]
    fn parse_epoch_urls_rejects_non_object_manifest() {
        assert!(parse_epoch_urls("netdev", &serde_json::json!([])).is_err());
    }

    #[test]
    fn decode_manifest_inflates_gzipped_json() {
        let compressed = gzip(br#"{"/lkml/git/0.git":{},"/lkml/git/1.git":{}}"#);
        let manifest = decode_manifest(&compressed).unwrap();
        let epochs = parse_epoch_urls("lkml", &manifest).unwrap();
        assert_eq!(epochs.len(), 2);
        assert_eq!(epochs[0].0, 1);
    }

    #[test]
    fn decode_manifest_rejects_corrupt_and_non_json_input() {
        assert!(decode_manifest(b"not gzip at all").is_err());
        assert!(decode_manifest(&gzip(b"not json")).is_err());
    }

    #[tokio::test]
    async fn failed_batch_is_retried_before_the_checkpoint_advances() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // Cover both a failed batch at the tip (final flush) and one followed
        // by more articles (next batch).
        for high in [101, 102] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let mut cycles = Vec::new();
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    stream.get_mut().write_all(b"200 ready\r\n").await.unwrap();
                    let mut articles = Vec::new();
                    loop {
                        let mut command = String::new();
                        stream.read_line(&mut command).await.unwrap();
                        let response = if command.starts_with("GROUP ") {
                            format!("211 {high} 1 {high} test.group\r\n")
                        } else if let Some(article) = command.trim().strip_prefix("ARTICLE ") {
                            articles.push(article.parse::<u64>().unwrap());
                            "220 article follows\r\nSubject: test\r\n.\r\n".into()
                        } else {
                            assert_eq!(command.trim(), "QUIT");
                            stream.get_mut().write_all(b"205 bye\r\n").await.unwrap();
                            break;
                        };
                        stream
                            .get_mut()
                            .write_all(response.as_bytes())
                            .await
                            .unwrap();
                    }
                    cycles.push(articles);
                }
                cycles
            });
            let mut settings = Settings::new().unwrap();
            settings.nntp.server = address.ip().to_string();
            settings.nntp.port = address.port();
            settings.mailing_lists.track = vec!["test:test.group".into()];
            settings.database.url = ":memory:".into();
            let db = Arc::new(Database::new(&settings.database).await.unwrap());
            db.migrate().await.unwrap();
            db.ensure_mailing_list("test", "test.group").await.unwrap();
            db.update_last_article_num("test.group", 1).await.unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::channel(100);
            let consumer = tokio::spawn(async move {
                let mut failed_once = false;
                while let Some(Event::ArticleFetched {
                    article_id,
                    receipt: Some(mut receipt),
                    ..
                }) = receiver.recv().await
                {
                    if article_id == "5" && !failed_once {
                        failed_once = true;
                    } else {
                        receipt.settle();
                    }
                }
            });
            let ingestor = Ingestor::new(settings, db.clone(), sender, None, true);
            ingestor.process_nntp_cycle().await.unwrap();
            assert_eq!(db.get_last_article_num("test.group").await.unwrap(), 4);
            ingestor.process_nntp_cycle().await.unwrap();
            assert_eq!(db.get_last_article_num("test.group").await.unwrap(), high);
            let cycles = server.await.unwrap();
            assert_eq!(cycles[0], (2..=101).collect::<Vec<_>>());
            assert_eq!(cycles[1], (5..=high).collect::<Vec<_>>());
            drop(ingestor);
            consumer.await.unwrap();
        }
    }

    #[test]
    fn test_is_mbox_separator() {
        assert!(is_mbox_separator(
            b"From user@example.com Mon Jan 1 00:00:00 2023\n"
        ));
        assert!(!is_mbox_separator(b"From: user@example.com\n"));
        assert!(!is_mbox_separator(b"Subject: Test\n"));
        assert!(!is_mbox_separator(b"Some body text\n"));
    }

    #[test]
    fn test_extract_message_id() {
        let email = b"Subject: Test\nMessage-ID: <12345@example.com>\n\nBody";
        assert_eq!(extract_message_id(email), "12345@example.com");

        let email_no_brackets = b"Subject: Test\nMessage-ID: 12345@example.com\n\nBody";
        assert_eq!(extract_message_id(email_no_brackets), "12345@example.com");

        let email_mixed_case = b"Subject: Test\nmessage-id: <12345@example.com>\n\nBody";
        assert_eq!(extract_message_id(email_mixed_case), "12345@example.com");

        let email_missing = b"Subject: Test\n\nBody";
        assert_eq!(extract_message_id(email_missing), "unknown");
    }

    #[test]
    fn test_split_mbox() {
        let mbox = b"From user@example.com Mon Jan 1 00:00:00 2023\n\
Subject: Patch 1\n\
Message-ID: <1@example.com>\n\
\n\
Body 1\n\
\n\
From user@example.com Mon Jan 1 00:00:01 2023\n\
Subject: Patch 2\n\
Message-ID: <2@example.com>\n\
\n\
Body 2\n";

        let messages = split_mbox(mbox);
        assert_eq!(messages.len(), 2);

        let msg1 = String::from_utf8_lossy(&messages[0]);
        assert!(msg1.contains("Subject: Patch 1"));
        assert!(msg1.contains("Body 1"));
        assert!(!msg1.contains("From user@example.com"));

        let msg2 = String::from_utf8_lossy(&messages[1]);
        assert!(msg2.contains("Subject: Patch 2"));
        assert!(msg2.contains("Body 2"));
        assert!(!msg2.contains("From user@example.com"));
    }

    #[test]
    fn test_split_mbox_single() {
        let mbox = b"From user@example.com Mon Jan 1 00:00:00 2023\n\
Subject: Patch 1\n\
Message-ID: <1@example.com>\n\
\n\
Body 1\n";

        let messages = split_mbox(mbox);
        assert_eq!(messages.len(), 1);
        let msg1 = String::from_utf8_lossy(&messages[0]);
        assert!(msg1.contains("Subject: Patch 1"));
    }

    #[test]
    fn test_split_git_format_patch() {
        let raw = b"From b99d70c0d1380f1368fd4a82271280c4fd28558b Mon Sep 17 00:00:00 2001
From: Tony Luck <tony.luck@intel.com>
Date: Wed, 25 Oct 2023 13:25:13 -0700
Subject: [PATCH 1/5] x86/cpu: Add model number for Intel Arrow Lake mobile
 processor

For \"reasons\" Intel has code-named this CPU with a \"_H\" suffix.

[ dhansen: As usual, apply this and send it upstream quickly to
	   make it easier for anyone who is doing work that
	   consumes this. ]

Signed-off-by: Tony Luck <tony.luck@intel.com>
Signed-off-by: Dave Hansen <dave.hansen@linux.intel.com>
Link: https://lore.kernel.org/all/20231025202513.12358-1-tony.luck%40intel.com
---
 arch/x86/include/asm/intel-family.h | 2 ++
 1 file changed, 2 insertions(+)

diff --git a/arch/x86/include/asm/intel-family.h b/arch/x86/include/asm/intel-family.h
index 5fcd85fd64fd..197316121f04 100644
--- a/arch/x86/include/asm/intel-family.h
+++ b/arch/x86/include/asm/intel-family.h
@@ -27,6 +27,7 @@
  *		_X	- regular server parts
  *		_D	- micro server parts
  *		_N,_P	- other mobile parts
+ *		_H	- premium mobile parts
  *		_S	- other client parts
  *
  *		Historical OPTDIFFs:
@@ -124,6 +125,7 @@
 #define INTEL_FAM6_METEORLAKE		0xAC
 #define INTEL_FAM6_METEORLAKE_L		0xAA
 
+#define INTEL_FAM6_ARROWLAKE_H		0xC5
 #define INTEL_FAM6_ARROWLAKE		0xC6
 
 #define INTEL_FAM6_LUNARLAKE_M		0xBD
-- 
2.53.0.rc2.204.g2597b5adb4-goog


From 128b0c9781c9f2651bea163cb85e52a6c7be0f9e Mon Sep 17 00:00:00 2001
From: Thomas Gleixner <tglx@linutronix.de>
Date: Wed, 25 Oct 2023 23:04:15 +0200
Subject: [PATCH 2/5] x86/i8259: Skip probing when ACPI/MADT advertises PCAT
 compatibility

David and a few others reported that on certain newer systems some legacy
interrupts fail to work correctly.

Debugging revealed that the BIOS of these systems leaves the legacy PIC in
uninitialized state which makes the PIC detection fail and the kernel
switches to a dummy implementation.

Unfortunately this fallback causes quite some code to fail as it depends on
checks for the number of legacy PIC interrupts or the availability of the
real PIC.

In theory there is no reason to use the PIC on any modern system when
IO/APIC is available, but the dependencies on the related checks cannot be
resolved trivially and on short notice. This needs lots of analysis and
rework.

The PIC detection has been added to avoid quirky checks and force selection
of the dummy implementation all over the place, especially in VM guest
scenarios. So it's not an option to revert the relevant commit as that
would break a lot of other scenarios.

One solution would be to try to initialize the PIC on detection fail and
retry the detection, but that puts the burden on everything which does not
have a PIC.

Fortunately the ACPI/MADT table header has a flag field, which advertises
in bit 0 that the system is PCAT compatible, which means it has a legacy
8259 PIC.

Evaluate that bit and if set avoid the detection routine and keep the real
PIC installed, which then gets initialized (for nothing) and makes the rest
of the code with all the dependencies work again.

Fixes: e179f6914152 (\"x86, irq, pic: Probe for legacy PIC and set legacy_pic appropriately\")
Reported-by: David Lazar <dlazar@gmail.com>
Signed-off-by: Thomas Gleixner <tglx@linutronix.de>
Tested-by: David Lazar <dlazar@gmail.com>
Reviewed-by: Hans de Goede <hdegoede@redhat.com>
Reviewed-by: Mario Limonciello <mario.limonciello@amd.com>
Cc: stable@vger.kernel.org
Closes: https://bugzilla.kernel.org/show_bug.cgi?id=218003
Link: https://lore.kernel.org/r/875y2u5s8g.ffs@tglx
---
 arch/x86/include/asm/i8259.h |  2 ++
 arch/x86/kernel/acpi/boot.c  |  3 +++
 arch/x86/kernel/i8259.c      | 38 ++++++++++++++++++++++++++++--------
 3 files changed, 35 insertions(+), 8 deletions(-)

diff --git a/arch/x86/include/asm/i8259.h b/arch/x86/include/asm/i8259.h
index 637fa1df3512..c715097e92fd 100644
--- a/arch/x86/include/asm/i8259.h
+++ b/arch/x86/include/asm/i8259.h
@@ -69,6 +69,8 @@ struct legacy_pic {
 	void (*make_irq)(unsigned int irq);
 };
 
+void legacy_pic_pcat_compat(void);
+
 extern struct legacy_pic *legacy_pic;
 extern struct legacy_pic null_legacy_pic;
 
diff --git a/arch/x86/kernel/acpi/boot.c b/arch/x86/kernel/acpi/boot.c
index 2a0ea38955df..c55c0ef47a18 100644
--- a/arch/x86/kernel/acpi/boot.c
+++ b/arch/x86/kernel/acpi/boot.c
@@ -148,6 +148,9 @@ static int __init acpi_parse_madt(struct acpi_table_header *table)
 		pr_debug(\"Local APIC address 0x%08x\\n\", madt->address);
 	}
 
+	if (madt->flags & ACPI_MADT_PCAT_COMPAT)
+		legacy_pic_pcat_compat();
+
 	/* ACPI 6.3 and newer support the online capable bit. */
 	if (acpi_gbl_FADT.header.revision > 6 ||
 	    (acpi_gbl_FADT.header.revision == 6 &&
diff --git a/arch/x86/kernel/i8259.c b/arch/x86/kernel/i8259.c
index 30a55207c000..c20d1832c481 100644
--- a/arch/x86/kernel/i8259.c
+++ b/arch/x86/kernel/i8259.c
@@ -32,6 +32,7 @@
  */
 static void init_8259A(int auto_eoi);
 
+static bool pcat_compat __ro_after_init;
 static int i8259A_auto_eoi;
 DEFINE_RAW_SPINLOCK(i8259A_lock);
 
@@ -299,15 +300,32 @@ static void unmask_8259A(void)
 
 static int probe_8259A(void)
 {
+	unsigned char new_val, probe_val = ~(1 << PIC_CASCADE_IR);
 	unsigned long flags;
-	unsigned char probe_val = ~(1 << PIC_CASCADE_IR);
-	unsigned char new_val;
+
+	/*
+	 * If MADT has the PCAT_COMPAT flag set, then do not bother probing
+	 * for the PIC. Some BIOSes leave the PIC uninitialized and probing
+	 * fails.
+	 *
+	 * Right now this causes problems as quite some code depends on
+	 * nr_legacy_irqs() > 0 or has_legacy_pic() == true. This is silly
+	 * when the system has an IO/APIC because then PIC is not required
+	 * at all, except for really old machines where the timer interrupt
+	 * must be routed through the PIC. So just pretend that the PIC is
+	 * there and let legacy_pic->init() initialize it for nothing.
+	 *
+	 * Alternatively this could just try to initialize the PIC and
+	 * repeat the probe, but for cases where there is no PIC that's
+	 * just pointless.
+	 */
+	if (pcat_compat)
+		return nr_legacy_irqs();
+
 	/*
-	 * Check to see if we have a PIC.
-	 * Mask all except the cascade and read
-	 * back the value we just wrote. If we don't
-	 * have a PIC, we will read 0xff as opposed to the
-	 * value we wrote.
+	 * Check to see if we have a PIC.  Mask all except the cascade and
+	 * read back the value we just wrote. If we don't have a PIC, we
+	 * will read 0xff as opposed to the value we wrote.
 	 */
 	raw_spin_lock_irqsave(&i8259A_lock, flags);
 
@@ -429,5 +447,9 @@ static int __init i8259A_init_ops(void)
 
 	return 0;
 }
-
 device_initcall(i8259A_init_ops);
+
+void __init legacy_pic_pcat_compat(void)
+{
+	pcat_compat = true;
+}
-- 
2.53.0.rc2.204.g2597b5adb4-goog


From bd94d86f490b70c58b3fc5739328a53ad4b18d86 Mon Sep 17 00:00:00 2001
From: Thomas Gleixner <tglx@linutronix.de>
Date: Wed, 25 Oct 2023 23:31:35 +0200
Subject: [PATCH 3/5] x86/tsc: Defer marking TSC unstable to a worker

Tetsuo reported the following lockdep splat when the TSC synchronization
fails during CPU hotplug:

   tsc: Marking TSC unstable due to check_tsc_sync_source failed

   WARNING: inconsistent lock state
   inconsistent {IN-HARDIRQ-W} -> {HARDIRQ-ON-W} usage.
   ffffffff8cfa1c78 (watchdog_lock){?.-.}-{2:2}, at: clocksource_watchdog+0x23/0x5a0
   {IN-HARDIRQ-W} state was registered at:
     _raw_spin_lock_irqsave+0x3f/0x60
     clocksource_mark_unstable+0x1b/0x90
     mark_tsc_unstable+0x41/0x50
     check_tsc_sync_source+0x14f/0x180
     sysvec_call_function_single+0x69/0x90

   Possible unsafe locking scenario:
     lock(watchdog_lock);
     <Interrupt>
       lock(watchdog_lock);

   stack backtrace:
    _raw_spin_lock+0x30/0x40
    clocksource_watchdog+0x23/0x5a0
    run_timer_softirq+0x2a/0x50
    sysvec_apic_timer_interrupt+0x6e/0x90

The reason is the recent conversion of the TSC synchronization function
during CPU hotplug on the control CPU to a SMP function call. In case
that the synchronization with the upcoming CPU fails, the TSC has to be
marked unstable via clocksource_mark_unstable().

clocksource_mark_unstable() acquires 'watchdog_lock', but that lock is
taken with interrupts enabled in the watchdog timer callback to minimize
interrupt disabled time. That's obviously a possible deadlock scenario,

Before that change the synchronization function was invoked in thread
context so this could not happen.

As it is not crucical whether the unstable marking happens slightly
delayed, defer the call to a worker thread which avoids the lock context
problem.

Fixes: 9d349d47f0e3 (\"x86/smpboot: Make TSC synchronization function call based\")
Reported-by: Tetsuo Handa <penguin-kernel@i-love.sakura.ne.jp>
Signed-off-by: Thomas Gleixner <tglx@linutronix.de>
Tested-by: Tetsuo Handa <penguin-kernel@i-love.sakura.ne.jp>
Cc: stable@vger.kernel.org
Link: https://lore.kernel.org/r/87zg064ceg.ffs@tglx
---
 arch/x86/kernel/tsc_sync.c | 10 +++++++++-
 1 file changed, 9 insertions(+), 1 deletion(-)

diff --git a/arch/x86/kernel/tsc_sync.c b/arch/x86/kernel/tsc_sync.c
index bbc440c93e08..1123ef3ccf90 100644
--- a/arch/x86/kernel/tsc_sync.c
+++ b/arch/x86/kernel/tsc_sync.c
@@ -15,6 +15,7 @@
  * ( The serial nature of the boot logic and the CPU hotplug lock
  *   protects against more than 2 CPUs entering this code. )
  */
+#include <linux/workqueue.h>
 #include <linux/topology.h>
 #include <linux/spinlock.h>
 #include <linux/kernel.h>
@@ -342,6 +343,13 @@ static inline unsigned int loop_timeout(int cpu)
 	return (cpumask_weight(topology_core_cpumask(cpu)) > 1) ? 2 : 20;
 }
 
+static void tsc_sync_mark_tsc_unstable(struct work_struct *work)
+{
+	mark_tsc_unstable(\"check_tsc_sync_source failed\");
+}
+
+static DECLARE_WORK(tsc_sync_work, tsc_sync_mark_tsc_unstable);
+
 /*
  * The freshly booted CPU initiates this via an async SMP function call.
  */
@@ -395,7 +403,7 @@ static void check_tsc_sync_source(void *__cpu)
 			\"turning off TSC clock.\\n\", max_warp);
 		if (random_warps)
 			pr_warn(\"TSC warped randomly betwe";

        let messages = split_mbox(raw);
        assert_eq!(messages.len(), 3);

        let msg1 = String::from_utf8_lossy(&messages[0]);
        assert!(msg1.contains(
            "Subject: [PATCH 1/5] x86/cpu: Add model number for Intel Arrow Lake mobile"
        ));
        assert!(msg1.contains("arch/x86/include/asm/intel-family.h | 2 ++"));

        let msg2 = String::from_utf8_lossy(&messages[1]);
        assert!(msg2.contains(
            "Subject: [PATCH 2/5] x86/i8259: Skip probing when ACPI/MADT advertises PCAT"
        ));
        assert!(
            msg2.contains("arch/x86/kernel/i8259.c      | 38 ++++++++++++++++++++++++++++--------")
        );

        let msg3 = String::from_utf8_lossy(&messages[2]);
        assert!(
            msg3.contains("Subject: [PATCH 3/5] x86/tsc: Defer marking TSC unstable to a worker")
        );
        assert!(msg3.contains("static DECLARE_WORK(tsc_sync_work, tsc_sync_mark_tsc_unstable);"));
    }

    #[test]
    fn test_extract_message_id_regression_no_brackets() {
        let raw = b"From: user\nMessage-ID: 12345@example.com\nSubject: Hi";
        assert_eq!(extract_message_id(raw), "12345@example.com");
    }

    #[test]
    fn test_resolve_tracked_group() {
        let groups = vec![
            "org.kernel.vger.bpf".to_string(),
            "org.kernel.vger.linux-kernel".to_string(),
            "dev.linux.lists.linux-rt-devel".to_string(),
            "org.kernel.vger.target-devel".to_string(),
            "org.kvack.linux-mm".to_string(),
        ];

        // Explicit name:group
        assert_eq!(
            resolve_tracked_group("custom:org.custom.group", Some(&groups)),
            ("custom".to_string(), "org.custom.group".to_string())
        );

        // Explicit full group name with dot
        assert_eq!(
            resolve_tracked_group("org.kernel.vger.bpf", Some(&groups)),
            (
                "org.kernel.vger.bpf".to_string(),
                "org.kernel.vger.bpf".to_string()
            )
        );

        // Dynamic resolution for standard list
        assert_eq!(
            resolve_tracked_group("bpf", Some(&groups)),
            ("bpf".to_string(), "org.kernel.vger.bpf".to_string())
        );

        // Hardcoded linux-mm
        assert_eq!(
            resolve_tracked_group("linux-mm", Some(&groups)),
            ("linux-mm".to_string(), "org.kvack.linux-mm".to_string())
        );

        // Canonical target-devel
        assert_eq!(
            resolve_tracked_group("target-devel", Some(&groups)),
            (
                "target-devel".to_string(),
                "org.kernel.vger.target-devel".to_string()
            )
        );

        // Legacy/alias linux-target
        assert_eq!(
            resolve_tracked_group("linux-target", Some(&groups)),
            (
                "linux-target".to_string(),
                "org.kernel.vger.target-devel".to_string()
            )
        );

        // Canonical linux-rt-devel
        assert_eq!(
            resolve_tracked_group("linux-rt-devel", Some(&groups)),
            (
                "linux-rt-devel".to_string(),
                "dev.linux.lists.linux-rt-devel".to_string()
            )
        );

        // Legacy/alias linux-rt
        assert_eq!(
            resolve_tracked_group("linux-rt", Some(&groups)),
            (
                "linux-rt".to_string(),
                "dev.linux.lists.linux-rt-devel".to_string()
            )
        );

        // Fallback when not in available groups
        assert_eq!(
            resolve_tracked_group("unknown-list", Some(&groups)),
            (
                "unknown-list".to_string(),
                "org.kernel.vger.unknown-list".to_string()
            )
        );

        // Email address resolution via derive_nntp_group
        assert_eq!(
            resolve_tracked_group("bpf@vger.kernel.org", None),
            ("bpf".to_string(), "org.kernel.vger.bpf".to_string())
        );
    }

    #[tokio::test]
    async fn test_watermark_clamp_when_ahead_of_server_tip() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut fetched_per_cycle = Vec::new();
            // Cycle 1: server high is 103 (below stored 500), so watermark clamps to 3 and fetches 4..=103.
            // Cycle 2: server high is 0 (spool error), so watermark is preserved at 103 without fetching.
            for high in [103u64, 0u64] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                stream.get_mut().write_all(b"200 ready\r\n").await.unwrap();
                let mut articles = Vec::new();
                loop {
                    let mut command = String::new();
                    stream.read_line(&mut command).await.unwrap();
                    let response = if command.starts_with("GROUP ") {
                        format!("211 {high} 1 {high} test.group\r\n")
                    } else if let Some(article) = command.trim().strip_prefix("ARTICLE ") {
                        articles.push(article.parse::<u64>().unwrap());
                        "220 article follows\r\nSubject: test\r\n.\r\n".into()
                    } else {
                        assert_eq!(command.trim(), "QUIT");
                        stream.get_mut().write_all(b"205 bye\r\n").await.unwrap();
                        break;
                    };
                    stream
                        .get_mut()
                        .write_all(response.as_bytes())
                        .await
                        .unwrap();
                }
                fetched_per_cycle.push(articles);
            }
            fetched_per_cycle
        });

        let mut settings = Settings::new().unwrap();
        settings.nntp.server = address.ip().to_string();
        settings.nntp.port = address.port();
        settings.mailing_lists.track = vec!["test:test.group".into()];
        settings.database.url = ":memory:".into();
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        db.ensure_mailing_list("test", "test.group").await.unwrap();
        db.update_last_article_num("test.group", 500).await.unwrap();

        let (sender, mut receiver) = tokio::sync::mpsc::channel(100);
        let consumer = tokio::spawn(async move {
            while let Some(Event::ArticleFetched {
                receipt: Some(mut receipt),
                ..
            }) = receiver.recv().await
            {
                receipt.settle();
            }
        });

        let ingestor = Ingestor::new(settings, db.clone(), sender, None, true);
        ingestor.process_nntp_cycle().await.unwrap();
        assert_eq!(db.get_last_article_num("test.group").await.unwrap(), 103);

        ingestor.process_nntp_cycle().await.unwrap();
        assert_eq!(db.get_last_article_num("test.group").await.unwrap(), 103);

        let fetched = server.await.unwrap();
        assert_eq!(fetched[0], (4..=103).collect::<Vec<_>>());
        assert!(fetched[1].is_empty());
        drop(ingestor);
        consumer.await.unwrap();
    }

    #[tokio::test]
    async fn test_bootstrap_repo_redacts_secrets_on_failure() {
        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".into();
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let ingestor = Ingestor::new(settings, db, sender, None, true);

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path().join("archive.git");
        let secret_url =
            "https://gituser:s3cr3t_p4ss@127.0.0.1:1/nonexistent.git?token=secret_tok_123";

        let err = ingestor
            .bootstrap_repo(secret_url, &repo_path, 1)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("[REDACTED]"),
            "expected redacted error, got: {err}"
        );
        assert!(
            !err.contains("s3cr3t_p4ss"),
            "leaked password in error: {err}"
        );
        assert!(
            !err.contains("secret_tok_123"),
            "leaked token in error: {err}"
        );
    }

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// The protocol pinning must precede the subcommand: git only reads
    /// -c options placed before it.
    fn assert_protocol_restricted(args: &[String], subcommand: &str) {
        let restrictions = crate::git_ops::GIT_PROTOCOL_RESTRICTIONS;
        let pinned = args
            .windows(restrictions.len())
            .position(|window| window == restrictions);
        let command = args.iter().position(|arg| arg == subcommand);
        assert!(
            matches!((pinned, command), (Some(p), Some(c)) if p < c),
            "{subcommand} is not protocol restricted: {args:?}"
        );
    }

    #[test]
    fn test_bootstrap_clone_command_restricts_protocols() {
        let path = std::path::Path::new("/nonexistent/archive.git");
        let args = args_of(&bootstrap_clone_command(
            "https://example.com/list/0",
            path,
            7,
        ));
        assert_protocol_restricted(&args, "clone");
        assert!(args.iter().any(|arg| arg == "--depth=7"), "{args:?}");
    }

    #[test]
    fn test_bootstrap_fetch_command_restricts_protocols() {
        let path = std::path::Path::new("/nonexistent/archive.git");
        let args = args_of(&bootstrap_fetch_command(path, 7));
        assert_protocol_restricted(&args, "fetch");
        assert!(args.iter().any(|arg| arg == "--depth=7"), "{args:?}");
    }

    /// Without the restriction git looks for a git-remote-nohelper
    /// executable and reports that the helper aborted; with it, git
    /// refuses the transport before running anything.
    #[tokio::test]
    async fn test_bootstrap_repo_clone_refuses_helper_transport() {
        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".into();
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let ingestor = Ingestor::new(settings, db, sender, None, true);

        let temp_dir = tempfile::tempdir().unwrap();
        let repo_path = temp_dir.path().join("archive.git");

        let err = ingestor
            .bootstrap_repo("nohelper::unused", &repo_path, 1)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("transport 'nohelper' not allowed"),
            "expected git to refuse the helper transport, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_nntp_cycle_recovers_after_failed_reconnect() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Connection 1 (g1): greet, then drop socket on GROUP g1.
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream.write_all(b"200 ready\r\n").await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut cmd = String::new();
                reader.read_line(&mut cmd).await.unwrap();
                assert_eq!(cmd.trim(), "GROUP test.g1");
            }

            // Connection 2 (reconnect for g2): drop immediately before greeting so connect fails.
            {
                let (stream, _) = listener.accept().await.unwrap();
                drop(stream);
            }

            // Connection 3 (reconnect for g3): succeed and serve article 2.
            {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                stream.get_mut().write_all(b"200 ready\r\n").await.unwrap();
                loop {
                    let mut cmd = String::new();
                    if stream.read_line(&mut cmd).await.unwrap() == 0 {
                        break;
                    }
                    let resp = match cmd.trim() {
                        "GROUP test.g3" => "211 2 1 2 test.g3\r\n",
                        "ARTICLE 2" => "220 2 <m2@example.test> article\r\nSubject: ok\r\n.\r\n",
                        "QUIT" => {
                            stream.get_mut().write_all(b"205 bye\r\n").await.unwrap();
                            break;
                        }
                        other => panic!("unexpected NNTP command: {other}"),
                    };
                    stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let mut settings = Settings::new().unwrap();
        settings.nntp.server = address.ip().to_string();
        settings.nntp.port = address.port();
        settings.nntp.concurrency = 1;
        settings.mailing_lists.track = vec![
            "g1:test.g1".into(),
            "g2:test.g2".into(),
            "g3:test.g3".into(),
        ];
        settings.database.url = ":memory:".into();

        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        db.ensure_mailing_list("g3", "test.g3").await.unwrap();
        db.update_last_article_num("test.g3", 1).await.unwrap();

        let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
        let consumer = tokio::spawn(async move {
            let mut fetched = Vec::new();
            while let Some(Event::ArticleFetched {
                group,
                article_id,
                source,
                receipt,
                ..
            }) = receiver.recv().await
            {
                assert_eq!(source, MessageSource::Nntp);
                if let Some(mut r) = receipt {
                    r.settle();
                }
                fetched.push((group, article_id));
            }
            fetched
        });

        let ingestor = Ingestor::new(settings, db.clone(), sender, None, true);
        ingestor.process_nntp_cycle().await.unwrap();
        server.await.unwrap();
        drop(ingestor);

        let fetched = consumer.await.unwrap();
        assert_eq!(fetched, vec![("test.g3".to_string(), "2".to_string())]);
        assert_eq!(db.get_last_article_num("test.g3").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn test_nntp_cycle_aborts_after_consecutive_connect_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = accepts.clone();

        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });

        let mut settings = Settings::new().unwrap();
        settings.nntp.server = address.ip().to_string();
        settings.nntp.port = address.port();
        settings.nntp.concurrency = 1;
        settings.mailing_lists.track = (1..=8).map(|i| format!("g{i}:test.g{i}")).collect();
        settings.database.url = ":memory:".into();

        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::channel(8);
        let ingestor = Ingestor::new(settings, db, sender, None, true);

        let err = ingestor.process_nntp_cycle().await.unwrap_err();
        server.abort();

        assert!(
            err.to_string()
                .contains("Aborting NNTP cycle after 3 consecutive connection failures"),
            "unexpected error: {err}"
        );
        assert_eq!(accepts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_nntp_cycle_polls_groups_concurrently_with_isolated_trackers() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::Barrier;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Both worker sockets must reach GROUP simultaneously before either proceeds,
        // proving concurrent polling rather than serial execution.
        let barrier = Arc::new(Barrier::new(2));
        let barrier_srv = barrier.clone();

        let server = tokio::spawn(async move {
            let mut tasks = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let b = barrier_srv.clone();
                tasks.push(tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    stream.get_mut().write_all(b"200 ready\r\n").await.unwrap();
                    loop {
                        let mut cmd = String::new();
                        if stream.read_line(&mut cmd).await.unwrap() == 0 {
                            break;
                        }
                        let trimmed = cmd.trim();
                        if let Some(grp) = trimmed.strip_prefix("GROUP ") {
                            b.wait().await;
                            let high = if grp == "test.lossy" { 5 } else { 10 };
                            let resp = format!("211 {high} 1 {high} {grp}\r\n");
                            stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
                        } else if let Some(art) = trimmed.strip_prefix("ARTICLE ") {
                            let resp = format!(
                                "220 {art} <m{art}@example.test> article\r\nSubject: {art}\r\n.\r\n"
                            );
                            stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
                        } else if trimmed == "QUIT" {
                            stream.get_mut().write_all(b"205 bye\r\n").await.unwrap();
                            break;
                        }
                    }
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
        });

        let mut settings = Settings::new().unwrap();
        settings.nntp.server = address.ip().to_string();
        settings.nntp.port = address.port();
        settings.nntp.concurrency = 2;
        settings.mailing_lists.track = vec!["lossy:test.lossy".into(), "clean:test.clean".into()];
        settings.database.url = ":memory:".into();

        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        db.ensure_mailing_list("lossy", "test.lossy").await.unwrap();
        db.update_last_article_num("test.lossy", 2).await.unwrap();
        db.ensure_mailing_list("clean", "test.clean").await.unwrap();
        db.update_last_article_num("test.clean", 7).await.unwrap();

        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let consumer = tokio::spawn(async move {
            while let Some(Event::ArticleFetched {
                group,
                article_id,
                receipt: Some(mut receipt),
                ..
            }) = receiver.recv().await
            {
                // Drop article 4 of test.lossy unsettled; settle everything else.
                if !(group == "test.lossy" && article_id == "4") {
                    receipt.settle();
                }
            }
        });

        let ingestor = Ingestor::new(settings, db.clone(), sender, None, true);
        tokio::time::timeout(Duration::from_secs(5), ingestor.process_nntp_cycle())
            .await
            .expect("concurrent NNTP cycle timed out")
            .unwrap();
        server.await.unwrap();
        drop(ingestor);
        consumer.await.unwrap();

        // test.lossy stops at 3 (below lost article 4), while test.clean advances to 10
        // unaffected by test.lossy's lower lost article number!
        assert_eq!(db.get_last_article_num("test.lossy").await.unwrap(), 3);
        assert_eq!(db.get_last_article_num("test.clean").await.unwrap(), 10);
    }

    #[tokio::test]
    async fn test_ingest_git_objects_emits_git_archive_source() {
        let dir = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = crate::git_cmd::in_dir(dir.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "--quiet"]);
        run_git(&["config", "user.email", "dev@example.org"]);
        run_git(&["config", "user.name", "Dev"]);
        std::fs::write(
            dir.path().join("m"),
            "From: Dev <dev@example.org>\nMessage-ID: <arch@example.org>\nSubject: hi\n\nbody\n",
        )
        .unwrap();
        run_git(&["add", "m"]);
        run_git(&["commit", "-q", "-m", "msg"]);

        let mut settings = Settings::new().unwrap();
        settings.database.url = ":memory:".into();
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let ingestor = Ingestor::new(settings, db, sender, None, true);
        let count = ingestor
            .ingest_git_objects("test.archive", dir.path(), None)
            .await
            .unwrap();
        assert_eq!(count, 1);
        match receiver.recv().await.unwrap() {
            Event::ArticleFetched {
                group,
                source,
                receipt,
                ..
            } => {
                assert_eq!(group, "test.archive");
                assert_eq!(source, MessageSource::GitArchive);
                assert!(receipt.is_none());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
