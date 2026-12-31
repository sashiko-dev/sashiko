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

use crate::db::{Database, PatchworkOutboxRow};
use crate::email_policy::{EmailPolicyConfig, extract_bare_email};
use crate::patchwork::{PatchworkCheckError, PatchworkList};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

pub struct PatchworkWorker {
    db: Arc<Database>,
    email_policy_path: String,
    max_retries: u32,
    dry_run: bool,
}

impl PatchworkWorker {
    pub fn new(
        db: Arc<Database>,
        email_policy_path: String,
        max_retries: u32,
        dry_run: bool,
    ) -> Self {
        Self {
            db,
            email_policy_path,
            max_retries,
            dry_run,
        }
    }

    /// Resolve the patchwork API token for a given api_url, and the
    /// enabled mailing lists that post to it, by loading the email
    /// policy config and matching against subsystem policies.
    /// Tokens are never stored in the database -- they are resolved
    /// from the config file (and SASHIKO_PATCHWORK_TOKEN env var) at
    /// delivery time.
    async fn resolve_target(
        &self,
        api_url: &str,
    ) -> Result<(Option<String>, Vec<PatchworkList>), String> {
        let config = EmailPolicyConfig::load_async(&self.email_policy_path)
            .await
            .map_err(|e| {
                format!(
                    "failed to load email policy from {} for token resolution: {}",
                    self.email_policy_path, e
                )
            })?;

        // Check mailing list policies for a matching api_url
        let lists: Vec<PatchworkList> = config
            .lists
            .iter()
            .filter(|(_, sub)| {
                sub.patchwork.enabled && sub.patchwork.api_url.as_deref() == Some(api_url)
            })
            .map(|(list_email, sub)| PatchworkList {
                email: extract_bare_email(list_email),
                token: sub.patchwork.token.clone(),
            })
            .collect();
        if let Some(first) = lists.first() {
            return Ok((first.token.clone(), lists));
        }

        // Fall back to defaults
        if config.defaults.patchwork.enabled
            && config.defaults.patchwork.api_url.as_deref() == Some(api_url)
        {
            return Ok((config.defaults.patchwork.token.clone(), lists));
        }

        Ok((None, lists))
    }

    /// Compute the backoff delay in seconds based on retry count.
    fn backoff_seconds(retry_count: i64) -> i64 {
        match retry_count {
            0 => 5,
            1 => 30,
            _ => 180,
        }
    }

    pub async fn run(&self) {
        info!("Starting Patchwork Worker...");
        // post_patchwork_check is awaited inline by this sequential loop, so
        // the client must bound each request or a silent remote stalls the
        // whole outbox.
        let client = match crate::worker::outbox_client() {
            Ok(client) => client,
            Err(e) => {
                error!("Failed to build patchwork HTTP client: {}", e);
                return;
            }
        };
        loop {
            if let Err(e) = self.db.sweep_ghost_patchwork().await {
                error!("Failed to sweep ghost patchwork entries: {}", e);
            }

            match self.db.lock_pending_patchwork().await {
                Ok(Some(entry)) => {
                    self.deliver(&client, entry).await;
                }
                Ok(None) => {
                    sleep(Duration::from_secs(5)).await;
                }
                Err(e) => {
                    error!("Database error while locking patchwork entry: {}", e);
                    sleep(Duration::from_secs(10)).await;
                }
            }
        }
    }

    async fn deliver(&self, client: &reqwest::Client, entry: PatchworkOutboxRow) {
        if self.dry_run {
            info!(
                "DRY RUN: Would have posted patchwork check ID {} ({}) for msgid {} to {}",
                entry.id, entry.check_state, entry.patch_msg_id, entry.api_url
            );
            if let Err(e) = self.db.mark_patchwork_dry_run(entry.id).await {
                error!("Failed to mark patchwork {} as dry-run: {}", entry.id, e);
            } else {
                crate::metrics::inc_outbox_event(
                    crate::metrics::OutboxChannel::Patchwork,
                    crate::metrics::OutboxOutcome::DryRun,
                );
            }
            return;
        }

        debug!(
            "Processing patchwork check ID {} for msgid {}",
            entry.id, entry.patch_msg_id
        );

        // Resolve the token from config at delivery time, not from the
        // database row. A policy load error stays retryable instead of
        // being treated as a terminal missing-token configuration.
        let (token, lists) = match self.resolve_target(&entry.api_url).await {
            Ok(target) => target,
            Err(e) => {
                self.handle_failure(&entry, PatchworkCheckError::Api(e))
                    .await;
                return;
            }
        };

        match crate::patchwork::post_patchwork_check(
            client,
            &entry.api_url,
            token.as_deref(),
            &lists,
            &entry.patch_msg_id,
            &entry.check_state,
            &entry.description,
            &entry.target_url,
        )
        .await
        {
            Ok(()) => {
                info!("Successfully posted patchwork check ID {}", entry.id);
                crate::metrics::inc_outbox_event(
                    crate::metrics::OutboxChannel::Patchwork,
                    crate::metrics::OutboxOutcome::Sent,
                );
                if let Err(e) = self.db.mark_patchwork_sent(entry.id).await {
                    error!("Failed to mark patchwork {} as sent: {}", entry.id, e);
                }
            }
            Err(e) => self.handle_failure(&entry, e).await,
        }
    }

    async fn handle_failure(&self, entry: &PatchworkOutboxRow, err: PatchworkCheckError) {
        let terminal = match &err {
            PatchworkCheckError::NotIndexedYet => {
                debug!("Patchwork check ID {} not ready yet: {}", entry.id, err);
                false
            }
            PatchworkCheckError::MissingToken => {
                warn!("Patchwork check ID {} skipped: {}", entry.id, err);
                true
            }
            PatchworkCheckError::Api(_) => {
                error!("Patchwork check failed for ID {}: {}", entry.id, err);
                false
            }
        };
        if terminal || entry.retry_count + 1 >= self.max_retries as i64 {
            crate::metrics::inc_outbox_event(
                crate::metrics::OutboxChannel::Patchwork,
                crate::metrics::OutboxOutcome::Failed,
            );
            if let Err(db_err) = self
                .db
                .mark_patchwork_failed(entry.id, &err.to_string())
                .await
            {
                error!(
                    "Failed to mark patchwork {} as failed: {}",
                    entry.id, db_err
                );
            }
        } else {
            // Schedule retry with a future timestamp instead of blocking
            // the worker loop.
            let delay = Self::backoff_seconds(entry.retry_count);
            let retry_at = chrono::Utc::now().timestamp() + delay;
            if let Err(db_err) = self.db.set_patchwork_retry_at(entry.id, retry_at).await {
                error!("Failed to schedule retry for {}: {}", entry.id, db_err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    async fn setup_db_with_pending_check(api_url: &str) -> (Arc<Database>, PatchworkOutboxRow) {
        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".to_string(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();
        let thread_id = db
            .create_thread("<pw@example.org>", "patch", 1000)
            .await
            .unwrap();
        db.create_message(
            "<pw@example.org>",
            thread_id,
            None,
            "Author <a@example.org>",
            "patch",
            1000,
            "body",
            "mptcp@lists.linux.dev",
            "",
            None,
            None,
        )
        .await
        .unwrap();
        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "<pw@example.org>",
                "patch",
                "Author <a@example.org>",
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
            .await
            .unwrap()
            .unwrap();
        db.insert_patchwork_outbox(
            ps_id,
            "Pending",
            "<pw@example.org>",
            api_url,
            "success",
            "clean",
            "https://sashiko.dev/#/patchset/pw@example.org?part=1",
            "sashiko",
        )
        .await
        .unwrap();
        let entry = db.lock_pending_patchwork().await.unwrap().unwrap();
        (db, entry)
    }

    async fn read_outbox_row(db: &Database, id: i64) -> (String, i64, Option<i64>, Option<String>) {
        let mut rows = db
            .read_conn()
            .query(
                "SELECT status, retry_count, locked_at, error_log FROM patchwork_outbox WHERE id = ?",
                libsql::params![id],
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        (
            row.get(0).unwrap(),
            row.get(1).unwrap(),
            row.get(2).unwrap(),
            row.get(3).unwrap(),
        )
    }

    async fn spawn_counting_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_task.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
                    )
                    .await;
            }
        });
        (format!("http://{}", addr), hits, handle)
    }

    #[tokio::test]
    async fn test_worker_fails_missing_token_without_http_or_retry() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("mailing_lists.toml");
        let (api_url, hits, server) = spawn_counting_server().await;
        // Explicit empty token blocks SASHIKO_PATCHWORK_TOKEN from filling it
        // if set in the host environment.
        std::fs::write(
            &policy_path,
            format!(
                "[\"mptcp@lists.linux.dev\".patchwork]\nenabled = true\napi_url = \"{api_url}\"\ntoken = \"\"\n"
            ),
        )
        .unwrap();

        let (db, entry) = setup_db_with_pending_check(&api_url).await;
        let worker = PatchworkWorker::new(
            Arc::clone(&db),
            policy_path.to_str().unwrap().to_string(),
            3,
            false,
        );
        let client = crate::worker::outbox_client().unwrap();

        worker.deliver(&client, entry.clone()).await;
        tokio::task::yield_now().await;
        server.abort();

        let (status, retry_count, locked_at, error_log) = read_outbox_row(&db, entry.id).await;
        assert_eq!(status, "Failed");
        assert_eq!(retry_count, 0);
        assert!(locked_at.is_none());
        assert_eq!(
            error_log.as_deref(),
            Some("Patchwork API token is not configured")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_worker_retries_policy_load_error_without_http() {
        let dir = tempfile::tempdir().unwrap();
        let bad_policy = dir.path().join("broken.toml");
        std::fs::write(&bad_policy, "[\"mptcp@lists.linux.dev\".patchwork\n").unwrap();
        let (api_url, hits, server) = spawn_counting_server().await;

        let (db, entry) = setup_db_with_pending_check(&api_url).await;
        let worker = PatchworkWorker::new(
            Arc::clone(&db),
            bad_policy.to_str().unwrap().to_string(),
            3,
            false,
        );
        let client = crate::worker::outbox_client().unwrap();

        worker.deliver(&client, entry.clone()).await;
        tokio::task::yield_now().await;
        server.abort();

        let (status, retry_count, locked_at, _) = read_outbox_row(&db, entry.id).await;
        assert_eq!(status, "Pending");
        assert_eq!(retry_count, 1);
        assert!(locked_at.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_worker_posts_check_with_configured_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let api_url = format!("http://{}", addr);
        let server = tokio::spawn(async move {
            let responses = [
                (
                    "HTTP/1.1 200 OK",
                    r#"[{"id": 42, "project": {"list_email": "mptcp@lists.linux.dev"}}]"#,
                ),
                ("HTTP/1.1 201 Created", "{}"),
            ];
            let mut auths = Vec::new();
            for (status_line, body) in responses {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let mut auth = String::new();
                let mut content_length = 0usize;
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            auth = val.trim().to_string();
                        } else if name.eq_ignore_ascii_case("content-length") {
                            content_length = val.trim().parse().unwrap();
                        }
                    }
                }
                let mut req_body = vec![0u8; content_length];
                stream.read_exact(&mut req_body).await.unwrap();
                auths.push(auth);
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.get_mut().write_all(resp.as_bytes()).await.unwrap();
                stream.get_mut().flush().await.unwrap();
            }
            auths
        });

        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("mailing_lists.toml");
        std::fs::write(
            &policy_path,
            format!(
                "[\"mptcp@lists.linux.dev\".patchwork]\nenabled = true\napi_url = \"{api_url}\"\ntoken = \"pw-secret\"\n"
            ),
        )
        .unwrap();

        let (db, entry) = setup_db_with_pending_check(&api_url).await;
        let worker = PatchworkWorker::new(
            Arc::clone(&db),
            policy_path.to_str().unwrap().to_string(),
            3,
            false,
        );
        let client = crate::worker::outbox_client().unwrap();

        worker.deliver(&client, entry.clone()).await;

        let auths = server.await.unwrap();
        assert_eq!(auths, vec!["Token pw-secret", "Token pw-secret"]);
        let (status, retry_count, locked_at, error_log) = read_outbox_row(&db, entry.id).await;
        assert_eq!(status, "Sent");
        assert_eq!(retry_count, 0);
        assert!(locked_at.is_none());
        assert!(error_log.is_none());
    }

    #[tokio::test]
    async fn test_worker_dry_run_marks_pending_without_http() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("mailing_lists.toml");
        let (api_url, hits, server) = spawn_counting_server().await;
        std::fs::write(
            &policy_path,
            format!(
                "[\"mptcp@lists.linux.dev\".patchwork]\nenabled = true\napi_url = \"{api_url}\"\ntoken = \"pw-secret\"\n"
            ),
        )
        .unwrap();

        let (db, entry) = setup_db_with_pending_check(&api_url).await;
        let worker = PatchworkWorker::new(
            Arc::clone(&db),
            policy_path.to_str().unwrap().to_string(),
            3,
            true,
        );
        let client = crate::worker::outbox_client().unwrap();

        worker.deliver(&client, entry.clone()).await;
        tokio::task::yield_now().await;
        server.abort();

        let (status, retry_count, locked_at, error_log) = read_outbox_row(&db, entry.id).await;
        assert_eq!(status, "Dry-Run");
        assert_eq!(retry_count, 0);
        assert!(locked_at.is_none());
        assert!(error_log.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}
