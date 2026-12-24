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
use crate::fetcher::FetchRequest;
use crate::forge::{DeliveryFailure, ForgeClient, ForgeRegistry};
use crate::settings::ForgeSettings;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

const MAX_POLL_PAGES: u32 = 5;
const POLL_PER_PAGE: u32 = 50;

pub struct ForgeWorker {
    db: Arc<Database>,
    settings: ForgeSettings,
    max_retries: u32,
    provider_id: String,
    client: Option<Box<dyn ForgeClient>>,
    fetch_sender: Option<mpsc::Sender<FetchRequest>>,
    repo_path: Option<PathBuf>,
}

impl ForgeWorker {
    pub fn new(db: Arc<Database>, settings: ForgeSettings, max_retries: u32) -> Self {
        let provider_id = settings
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or("github")
            .to_ascii_lowercase();
        let client = ForgeRegistry::builtins()
            .get(&provider_id)
            .and_then(|provider| provider.client(&settings, None));
        Self {
            db,
            provider_id,
            client,
            settings,
            max_retries,
            fetch_sender: None,
            repo_path: None,
        }
    }

    pub fn with_poller(
        mut self,
        fetch_sender: mpsc::Sender<FetchRequest>,
        repo_path: PathBuf,
    ) -> Self {
        self.fetch_sender = Some(fetch_sender);
        self.repo_path = Some(repo_path);
        self
    }

    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.client = ForgeRegistry::builtins()
            .get(&self.provider_id)
            .and_then(|provider| provider.client(&self.settings, Some(&api_base.into())));
        self
    }

    /// Fetches forge request reviews, inline review comments, and issue comments
    /// for `(repo, pr_number)` and upserts them into `forge_comments`.
    pub async fn sync_pr_feedback(
        &self,
        provider: &str,
        repo: &str,
        pr_number: i64,
    ) -> Result<usize, String> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;
        let Some(adapter) = self
            .client
            .as_deref()
            .filter(|_| provider == self.provider_id)
        else {
            return Err(format!("no configured feedback client for {provider}"));
        };
        let comments = adapter.feedback(&client, repo, pr_number).await?;
        let count = comments.len();
        self.db
            .upsert_forge_comments(&comments)
            .await
            .map_err(|e| format!("failed to upsert forge comments: {e}"))?;
        Ok(count)
    }

    pub async fn resolve_polled_repos(&self) -> Vec<String> {
        match self.client.as_deref() {
            Some(adapter) => adapter.repositories(self.repo_path.as_deref()).await,
            None => Vec::new(),
        }
    }

    pub async fn poll_repos_once(&self, client: &reqwest::Client) -> usize {
        let Some(ref fetch_sender) = self.fetch_sender else {
            return 0;
        };
        let Some(adapter) = self.client.as_deref() else {
            return 0;
        };
        let repos = adapter.repositories(self.repo_path.as_deref()).await;
        let mut total_ingested = 0;
        for repo in repos {
            let now = chrono::Utc::now().timestamp();
            let watermark = match self
                .db
                .bootstrap_or_get_forge_poll_watermark(&repo, now)
                .await
            {
                Ok(ts) => ts,
                Err(e) => {
                    error!("Failed to load forge poll watermark for {}: {}", repo, e);
                    continue;
                }
            };

            let mut max_updated_at = watermark;
            let mut had_poll_error = false;
            let mut had_ingest_error = false;
            let mut had_skipped_item = false;
            let mut reached_watermark = false;
            let mut saw_last_page = false;

            for page in 1..=MAX_POLL_PAGES {
                let result = adapter
                    .open_requests(client, &repo, page, POLL_PER_PAGE)
                    .await;
                let pulls_page = match result {
                    Ok(p) => p,
                    Err(e) => {
                        warn!(
                            "Failed to poll open forge requests for {} (page {}): {}",
                            repo, page, e
                        );
                        had_poll_error = true;
                        break;
                    }
                };

                had_skipped_item |= pulls_page.skipped_count > 0;
                if (pulls_page.raw_count as u32) < POLL_PER_PAGE {
                    saw_last_page = true;
                }
                for pr in pulls_page.items {
                    max_updated_at = max_updated_at.max(pr.updated_at);
                    if pr.updated_at < watermark {
                        reached_watermark = true;
                        break;
                    }

                    let pr_number = pr.metadata.pr_number;
                    if let Some(ref author) = pr.metadata.author
                        && crate::forge::is_dependabot_author(author)
                    {
                        continue;
                    }
                    match self
                        .db
                        .has_forge_pr_head_ingested(
                            &self.provider_id,
                            &repo,
                            pr_number,
                            &pr.metadata.head_sha,
                        )
                        .await
                    {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => {
                            error!(
                                "Failed to check ingestion state for polled forge request {}#{}: {}",
                                repo, pr_number, e
                            );
                            had_ingest_error = true;
                            continue;
                        }
                    }

                    let head_short = &pr.metadata.head_sha[..8.min(pr.metadata.head_sha.len())];
                    match crate::server::ingest_forge_pull_request(
                        &self.db,
                        fetch_sender,
                        adapter.name(),
                        pr.metadata.clone(),
                    )
                    .await
                    {
                        Ok(true) => {
                            info!(
                                "Polled and queued forge request {}#{} (head {}) for review",
                                repo, pr_number, head_short
                            );
                            total_ingested += 1;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            error!(
                                "Failed to ingest polled forge request {}#{}: {}",
                                repo, pr_number, e
                            );
                            had_ingest_error = true;
                        }
                    }
                }

                if reached_watermark || saw_last_page {
                    break;
                }
            }

            if !had_poll_error
                && !had_ingest_error
                && !had_skipped_item
                && (reached_watermark || saw_last_page)
                && let Err(e) = self
                    .db
                    .set_forge_poll_watermark(&repo, max_updated_at.max(watermark))
                    .await
            {
                error!("Failed to update forge poll watermark for {}: {}", repo, e);
            }
        }

        total_ingested
    }

    pub async fn run_poller(&self) {
        if self.settings.poll_interval_secs == 0 {
            info!("Forge PR polling disabled (forge.poll_interval_secs = 0)");
            return;
        }
        let client = match crate::worker::outbox_client() {
            Ok(client) => client,
            Err(e) => {
                error!("Failed to build forge poller HTTP client: {}", e);
                return;
            }
        };
        let repos = self.resolve_polled_repos().await;
        info!(
            "Starting Forge PR Poller (interval: {}s, repos: {:?})...",
            self.settings.poll_interval_secs, repos
        );
        self.poll_repos_once(&client).await;
        let delay = Duration::from_secs(self.settings.poll_interval_secs.max(10));
        loop {
            sleep(delay).await;
            self.poll_repos_once(&client).await;
        }
    }

    fn backoff_seconds(retry_count: i64) -> i64 {
        match retry_count {
            0 => 5,
            1 => 30,
            _ => 180,
        }
    }

    pub async fn run(&self) {
        info!("Starting Forge Worker...");
        // Every forge call below (token exchange and comment posting) is
        // awaited inline by this sequential loop, so the client must bound
        // each request or a silent remote stalls the whole outbox.
        let client = match crate::worker::outbox_client() {
            Ok(client) => client,
            Err(e) => {
                error!("Failed to build forge HTTP client: {}", e);
                return;
            }
        };
        loop {
            if let Err(e) = self.db.sweep_ghost_forge_outbox().await {
                error!("Failed to sweep ghost forge outbox entries: {}", e);
            }

            match self.deliver_next(&client).await {
                Ok(true) => {}
                Ok(false) => {
                    sleep(Duration::from_secs(5)).await;
                }
                Err(e) => {
                    error!("Database error while locking forge outbox entry: {}", e);
                    sleep(Duration::from_secs(10)).await;
                }
            }
        }
    }

    async fn deliver_next(&self, client: &reqwest::Client) -> anyhow::Result<bool> {
        let Some(entry) = self.db.lock_pending_forge_outbox(&self.provider_id).await? else {
            return Ok(false);
        };
        self.deliver(client, entry).await;
        Ok(true)
    }

    async fn deliver(&self, client: &reqwest::Client, entry: crate::db::ForgeOutboxRow) {
        let target = entry
            .mr_url
            .as_deref()
            .and_then(|url| ForgeRegistry::builtins().request_target(url, entry.pr_number));
        let adapter = target
            .filter(|(provider, repo)| {
                *provider == entry.provider && repo.eq_ignore_ascii_case(&entry.repo)
            })
            .and_then(|(provider, _)| {
                self.client
                    .as_deref()
                    .filter(|_| provider == self.provider_id)
            });
        let Some(adapter) = adapter else {
            let msg = format!("unsupported or mismatched forge target: {}", entry.provider);
            error!("Forge outbox ID {}: {}", entry.id, msg);
            if let Err(db_err) = self.db.mark_forge_outbox_failed(entry.id, &msg).await {
                error!(
                    "Failed to mark forge outbox {} as failed: {}",
                    entry.id, db_err
                );
            } else {
                crate::metrics::inc_outbox_event(
                    crate::metrics::OutboxChannel::Forge,
                    crate::metrics::OutboxOutcome::Failed,
                );
            }
            return;
        };

        debug!(
            "Processing forge outbox ID {} for {}#{}",
            entry.id, entry.repo, entry.pr_number
        );

        match adapter
            .post_summary(client, &entry.repo, entry.pr_number, &entry.body)
            .await
        {
            Ok(status) => {
                info!(
                    "Posted forge request comment for {}#{} (outbox ID {}, HTTP {})",
                    entry.repo, entry.pr_number, entry.id, status
                );
                crate::metrics::inc_outbox_event(
                    crate::metrics::OutboxChannel::Forge,
                    crate::metrics::OutboxOutcome::Sent,
                );
                if let Err(e) = self.db.mark_forge_outbox_sent(entry.id).await {
                    error!("Failed to mark forge outbox {} as sent: {}", entry.id, e);
                }
            }
            Err(error) => {
                self.handle_failure(entry.id, entry.retry_count, error)
                    .await
            }
        }
    }

    async fn handle_failure(&self, id: i64, retry_count: i64, failure: DeliveryFailure) {
        let (terminal, err) = match failure {
            DeliveryFailure::Permanent(err) => (true, err),
            DeliveryFailure::Retryable(err) => (retry_count + 1 >= self.max_retries as i64, err),
        };
        error!("Failed to deliver forge outbox ID {}: {}", id, err);
        if terminal {
            crate::metrics::inc_outbox_event(
                crate::metrics::OutboxChannel::Forge,
                crate::metrics::OutboxOutcome::Failed,
            );
            if let Err(db_err) = self.db.mark_forge_outbox_failed(id, &err).await {
                error!("Failed to mark forge outbox {} as failed: {}", id, db_err);
            }
        } else {
            let delay = Self::backoff_seconds(retry_count);
            let retry_at = chrono::Utc::now().timestamp() + delay;
            if let Err(db_err) = self.db.set_forge_outbox_retry_at(id, retry_at, &err).await {
                error!(
                    "Failed to schedule retry for forge outbox {}: {}",
                    id, db_err
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn delivers_queued_github_summary_with_app_or_token() {
        for (use_app, response, max_retries, expected_status) in [
            (false, StatusCode::CREATED, 3, "Sent"),
            (true, StatusCode::CREATED, 3, "Sent"),
            (false, StatusCode::NOT_FOUND, 3, "Failed"),
            (false, StatusCode::UNPROCESSABLE_ENTITY, 3, "Failed"),
            (false, StatusCode::SERVICE_UNAVAILABLE, 3, "Pending"),
            (false, StatusCode::SERVICE_UNAVAILABLE, 1, "Failed"),
        ] {
            let db = Arc::new(
                Database::new(&crate::settings::DatabaseSettings {
                    url: ":memory:".into(),
                    token: String::new(),
                })
                .await
                .unwrap(),
            );
            db.migrate().await.unwrap();
            let registry = ForgeRegistry::builtins();
            let provider = registry.get("github").unwrap();
            let request_url = "https://github.com/org/gitlab-tools/pull/42";
            let payload = serde_json::json!({
                "action": "synchronize",
                "pull_request": {
                    "number": 42, "title": "Test review", "html_url": request_url,
                    "base": {"sha": "1".repeat(40)}, "head": {"sha": "2".repeat(40)}
                },
                "repository": {"clone_url": "https://github.com/org/gitlab-tools.git"}
            });
            let (_, metadata) = provider.parse_payload(&payload.to_string().into()).unwrap();
            let (sender, _receiver) = mpsc::channel(1);
            let mut config = crate::settings::Settings::new().unwrap();
            config.forge.post_mode = crate::settings::ForgePostMode::Live;
            assert!(
                crate::server::ingest_forge_pull_request(&db, &sender, provider.name(), metadata)
                    .await
                    .unwrap()
            );
            let fetch = db.lock_pending_fetch_queue().await.unwrap().unwrap();
            let patchset = db
                .find_patchset_id_by_msgid(&fetch.article_id)
                .await
                .unwrap()
                .unwrap();
            db.update_patchset_status(patchset, "Pending")
                .await
                .unwrap();
            let pending = db.get_pending_patchsets(1).await.unwrap().pop().unwrap();
            let sha = "2".repeat(40);
            db.create_message(
                &sha,
                pending.thread_id.unwrap(),
                pending.message_id.as_deref(),
                "Contributor",
                "subject",
                1,
                "commit message",
                "",
                "",
                None,
                None,
            )
            .await
            .unwrap();
            let patch = db
                .create_patch(patchset, &sha, 1, "diff --git a/a b/a")
                .await
                .unwrap();
            let review = db
                .create_review(patchset, Some(patch), "model", "test", None, None)
                .await
                .unwrap();
            db.complete_review(
                review,
                "Reviewed",
                "ok",
                Some("summary"),
                None,
                Some("review finding"),
                None,
            )
            .await
            .unwrap();
            db.update_patchset_status(patchset, "Reviewed")
                .await
                .unwrap();
            let diffs = db.get_patch_diffs(patchset).await.unwrap();
            crate::reviewer::Reviewer::queue_forge_pr_comment(&db, &config, &pending, &diffs)
                .await
                .unwrap();
            let mut settings = config.forge;
            settings.api_token = Some("personal-token".into());
            let mut app = Router::new();
            let expected = if use_app {
                settings.app_id = Some(7);
                settings.installation_id = Some(21);
                settings.app_private_key =
                    Some(include_str!("../../tests/fixtures/github-app-test.pem").into());
                app = app.route(
                    "/app/installations/21/access_tokens",
                    axum::routing::post(|headers: HeaderMap| async move {
                        let jwt = headers["authorization"]
                            .to_str()
                            .unwrap()
                            .strip_prefix("Bearer ")
                            .unwrap();
                        assert_eq!(jwt.split('.').count(), 3);
                        Json(serde_json::json!({"token": "installation-token"}))
                    }),
                );
                "Bearer installation-token"
            } else {
                "Bearer personal-token"
            };
            let app = app.route(
                "/repos/org/gitlab-tools/issues/42/comments",
                axum::routing::post(
                    move |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                        assert_eq!(headers["authorization"], expected);
                        assert!(body["body"].as_str().unwrap().contains("review finding"));
                        response
                    },
                ),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            if use_app {
                db.conn.execute("UPDATE patchsets SET mr_url = replace(mr_url, '/org/', '/Org/') WHERE id = ?", [patchset]).await.unwrap();
                db.conn
                    .execute(
                        "UPDATE forge_outbox SET provider = 'gitlab' WHERE patchset_id = ?",
                        [patchset],
                    )
                    .await
                    .unwrap();
                db.conn
                    .execute("PRAGMA user_version = 26", ())
                    .await
                    .unwrap();
                db.migrate().await.unwrap();
            }
            let http = crate::worker::outbox_client().unwrap();
            let mut other = settings.clone();
            other.provider = Some("gitlab".into());
            let other_worker = ForgeWorker::new(db.clone(), other, 3);
            assert!(!other_worker.deliver_next(&http).await.unwrap());
            let worker = ForgeWorker::new(db.clone(), settings, max_retries)
                .with_api_base(format!("http://{addr}"));
            let before_delivery = chrono::Utc::now().timestamp();
            assert!(worker.deliver_next(&http).await.unwrap());
            let mut rows = db
                .conn
                .query(
                    "SELECT status, next_retry_at FROM forge_outbox WHERE patchset_id = ?",
                    [patchset],
                )
                .await
                .unwrap();
            let row = rows.next().await.unwrap().unwrap();
            assert_eq!(row.get::<String>(0).unwrap(), expected_status);
            if expected_status == "Pending" {
                assert!(row.get::<i64>(1).unwrap() > before_delivery);
                assert!(!worker.deliver_next(&http).await.unwrap());
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn rejects_outbox_entries_without_a_matching_request() {
        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let observed = posts.clone();
        let app = Router::new().fallback(move || {
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                StatusCode::CREATED
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = Some("https://github.com/org/repo/pull/42");
        let http = crate::worker::outbox_client().unwrap();
        for (index, (request, number, provider, repo, configured)) in [
            (None, 42, "github", "org/repo", "github"),
            (url, 41, "github", "org/repo", "github"),
            (
                Some("https://github.com/org/repo/pull/41"),
                42,
                "github",
                "org/repo",
                "github",
            ),
            (url, 42, "gitlab", "org/repo", "github"),
            (url, 42, "github", "other/repo", "github"),
            (url, 42, "github", "org/repo", "gitlab"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = db
                .create_fetching_patchset(
                    &format!("target-{index}@sashiko.local"),
                    "Test PR",
                    None,
                    None,
                    request,
                    None,
                    Some(number),
                    None,
                )
                .await
                .unwrap();
            db.insert_forge_outbox(id, provider, repo, 42, None, "summary", "test", "Pending")
                .await
                .unwrap();
            let entry = db
                .lock_pending_forge_outbox(provider)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entry.mr_url.as_deref(), request.filter(|_| number == 42));
            let mut settings = crate::settings::Settings::new().unwrap().forge;
            settings.provider = Some(configured.into());
            settings.api_token = Some("test-token".into());
            let worker =
                ForgeWorker::new(db.clone(), settings, 3).with_api_base(format!("http://{addr}"));
            worker.deliver(&http, entry).await;
            let mut rows = db
                .conn
                .query(
                    "SELECT status FROM forge_outbox WHERE patchset_id = ?",
                    [id],
                )
                .await
                .unwrap();
            assert_eq!(
                rows.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .get::<String>(0)
                    .unwrap(),
                "Failed"
            );
        }
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[derive(Clone)]
    struct MockGitHubState {
        pulls: Arc<Mutex<serde_json::Value>>,
        reject_bearer_once: Arc<AtomicUsize>,
    }

    async fn mock_pulls_handler(
        State(state): State<MockGitHubState>,
        headers: HeaderMap,
    ) -> Result<Json<serde_json::Value>, StatusCode> {
        if headers.contains_key("authorization")
            && state.reject_bearer_once.fetch_sub(1, Ordering::SeqCst) == 1
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let body = state.pulls.lock().await.clone();
        Ok(Json(body))
    }

    #[tokio::test]
    async fn polling_does_not_retry_a_server_error_that_mentions_401() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/repos/org/repo/pulls",
            get({
                let calls = calls.clone();
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { (StatusCode::SERVICE_UNAVAILABLE, "upstream 401 Unauthorized") }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut settings = crate::settings::Settings::new().unwrap().forge;
        settings.api_token = Some("test".into());
        let client = ForgeRegistry::builtins()
            .get("github")
            .unwrap()
            .client(&settings, Some(&base))
            .unwrap();
        assert!(
            client
                .open_requests(&reqwest::Client::new(), "org/repo", 1, 10)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn test_poll_github_repos_reconciles_missed_draft_and_force_pushed_prs() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let now_rfc3339 = chrono::Utc::now().to_rfc3339();
        let base1 = "1111111111111111111111111111111111111111";
        let base2 = "9999999999999999999999999999999999999999";
        let head1 = "2222222222222222222222222222222222222222";
        let head2 = "3333333333333333333333333333333333333333";
        let draft_head = "4444444444444444444444444444444444444444";

        let initial_pulls = serde_json::json!([
            {
                "number": 735,
                "title": "Missed webhook PR",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/735",
                "draft": false,
                "updated_at": now_rfc3339,
                "user": { "login": "octocat" },
                "head": { "sha": head1 },
                "base": {
                    "sha": base1,
                    "repo": { "clone_url": "https://github.com/sashiko-dev/sashiko.git" }
                }
            },
            {
                "number": 736,
                "title": "Draft PR should be reviewed",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/736",
                "draft": true,
                "updated_at": now_rfc3339,
                "user": { "login": "octocat" },
                "head": { "sha": draft_head },
                "base": {
                    "sha": base1,
                    "repo": { "clone_url": "https://github.com/sashiko-dev/sashiko.git" }
                }
            },
            {
                "number": 737,
                "title": "Bump deps",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/737",
                "draft": false,
                "updated_at": now_rfc3339,
                "user": { "login": "dependabot[bot]" },
                "head": { "sha": head1 },
                "base": {
                    "sha": base1,
                    "repo": { "clone_url": "https://github.com/sashiko-dev/sashiko.git" }
                }
            }
        ]);

        let mock_state = MockGitHubState {
            pulls: Arc::new(Mutex::new(initial_pulls)),
            reject_bearer_once: Arc::new(AtomicUsize::new(1)),
        };
        let app = Router::new()
            .route("/repos/sashiko-dev/sashiko/pulls", get(mock_pulls_handler))
            .with_state(mock_state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.forge.enabled = true;
        settings.forge.api_token = Some("stale-token".to_string());
        settings.forge.repos = vec!["sashiko-dev/sashiko".to_string()];

        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let worker = ForgeWorker::new(db.clone(), settings.forge.clone(), 3)
            .with_poller(fetch_tx, PathBuf::from("."))
            .with_api_base(format!("http://{}", addr));

        let client = crate::worker::outbox_client().unwrap();

        // 1. First poll recovers from initial 401 via unauthenticated fallback,
        // ingests #735 and draft #736, and skips Dependabot #737.
        let count1 = worker.poll_repos_once(&client).await;
        assert_eq!(count1, 2);

        let f1 = db.lock_pending_fetch_queue().await.unwrap().unwrap();
        assert_eq!(f1.mr_number, Some(735));
        db.mark_fetch_queue_done(f1.id, f1.locked_at).await.unwrap();
        db.conn
            .execute(
                "UPDATE patchsets SET status = 'Reviewed' WHERE mr_number = 735",
                (),
            )
            .await
            .unwrap();

        let f2 = db.lock_pending_fetch_queue().await.unwrap().unwrap();
        assert_eq!(f2.mr_number, Some(736));
        db.mark_fetch_queue_done(f2.id, f2.locked_at).await.unwrap();
        db.conn
            .execute(
                "UPDATE patchsets SET status = 'Reviewed' WHERE mr_number = 736",
                (),
            )
            .await
            .unwrap();

        // 2. When main advances (base_sha changes to base2) but head_sha is unchanged,
        // polling must NOT re-ingest or re-review #735.
        let later_rfc3339 = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339();
        *mock_state.pulls.lock().await = serde_json::json!([
            {
                "number": 735,
                "title": "Missed webhook PR",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/735",
                "draft": false,
                "updated_at": later_rfc3339,
                "user": { "login": "octocat" },
                "head": { "sha": head1 },
                "base": {
                    "sha": base2,
                    "repo": { "clone_url": "https://github.com/sashiko-dev/sashiko.git" }
                }
            }
        ]);
        let count2 = worker.poll_repos_once(&client).await;
        assert_eq!(count2, 0);
        assert!(db.lock_pending_fetch_queue().await.unwrap().is_none());

        // 3. Force-pushing a new head_sha (head2) on #735 queues a [v2] review.
        let v2_rfc3339 = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        *mock_state.pulls.lock().await = serde_json::json!([
            {
                "number": 735,
                "title": "Missed webhook PR",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/735",
                "draft": false,
                "updated_at": v2_rfc3339,
                "user": { "login": "octocat" },
                "head": { "sha": head2 },
                "base": {
                    "sha": base2,
                    "repo": { "clone_url": "https://github.com/sashiko-dev/sashiko.git" }
                }
            }
        ]);
        let count3 = worker.poll_repos_once(&client).await;
        assert_eq!(count3, 1);
        let f3 = db.lock_pending_fetch_queue().await.unwrap().unwrap();
        assert_eq!(f3.mr_number, Some(735));
        assert_eq!(f3.commit_range, format!("{base2}..{head2}"));

        let mut rows = db
            .conn
            .query(
                "SELECT subject FROM patchsets WHERE mr_number = 735 ORDER BY id DESC LIMIT 1",
                (),
            )
            .await
            .unwrap();
        let latest_subject: String = rows.next().await.unwrap().unwrap().get(0).unwrap();
        assert!(
            latest_subject.contains("#735 [v2]: Missed webhook PR"),
            "unexpected subject: {latest_subject}"
        );
        drop(rows);
        db.mark_fetch_queue_done(f3.id, f3.locked_at).await.unwrap();
        db.conn
            .execute(
                "UPDATE patchsets SET status = 'Reviewed' WHERE id = (SELECT MAX(id) FROM patchsets WHERE mr_number = 735)",
                (),
            )
            .await
            .unwrap();

        // 4. Force-pushing #735 back to head1 (head1 -> head2 -> head1) queues [v3],
        // and a malformed item on the same page prevents advancing the watermark.
        let wm_before_v3 = db
            .bootstrap_or_get_forge_poll_watermark("sashiko-dev/sashiko", 999_999)
            .await
            .unwrap();
        let v3_rfc3339 = (chrono::Utc::now() + chrono::Duration::seconds(120)).to_rfc3339();
        *mock_state.pulls.lock().await = serde_json::json!([
            {
                "number": 735,
                "title": "Missed webhook PR",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/735",
                "draft": false,
                "updated_at": v3_rfc3339,
                "user": { "login": "octocat" },
                "head": { "sha": head1 },
                "base": {
                    "sha": base2,
                    "repo": { "clone_url": "https://github.com/sashiko-dev/sashiko.git" }
                }
            },
            {
                "number": 999,
                "title": "Malformed PR",
                "updated_at": v3_rfc3339,
                "head": { "sha": "not-a-sha" },
                "base": { "sha": base2 }
            }
        ]);
        let count4 = worker.poll_repos_once(&client).await;
        assert_eq!(count4, 1);
        let wm_after_v3 = db
            .bootstrap_or_get_forge_poll_watermark("sashiko-dev/sashiko", 999_999)
            .await
            .unwrap();
        assert_eq!(
            wm_after_v3, wm_before_v3,
            "watermark must not advance when a page contains skipped malformed items"
        );
        let mut rows_v3 = db
            .conn
            .query(
                "SELECT subject, status FROM patchsets WHERE mr_number = 735 ORDER BY id DESC LIMIT 1",
                (),
            )
            .await
            .unwrap();
        let row_v3 = rows_v3.next().await.unwrap().unwrap();
        let v3_subject: String = row_v3.get(0).unwrap();
        let v3_status: String = row_v3.get(1).unwrap();
        assert!(
            v3_subject.contains("#735 [v3]: Missed webhook PR"),
            "unexpected v3 subject: {v3_subject}"
        );
        assert_eq!(v3_status, "Fetching");

        server_handle.abort();
    }
}
