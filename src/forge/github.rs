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

use super::{
    DeliveryFailure, ForgeClient, ForgeFetchedComment, ForgeRequestsPage, GitHubRequestError,
};
use crate::settings::ForgeSettings;
use std::{collections::HashSet, path::Path};
use tokio::sync::Mutex;
use tracing::warn;

pub(super) struct GitHubClient {
    settings: ForgeSettings,
    api_base: String,
    cached_token: Mutex<Option<(String, i64)>>,
}

impl GitHubClient {
    pub(super) fn new(settings: ForgeSettings, base: Option<&str>) -> Self {
        Self {
            settings,
            api_base: base.unwrap_or("https://api.github.com").into(),
            cached_token: Mutex::new(None),
        }
    }

    async fn load_private_key(&self) -> Result<String, String> {
        if let Some(ref pem) = self.settings.app_private_key
            && !pem.trim().is_empty()
        {
            return Ok(pem.clone());
        }
        if let Some(ref path) = self.settings.app_private_key_path
            && !path.trim().is_empty()
        {
            return tokio::fs::read_to_string(path).await.map_err(|e| {
                format!("failed to read GitHub App private key from {}: {}", path, e)
            });
        }
        Err("no GitHub App private key configured".to_string())
    }

    async fn invalidate_cached_token(&self) {
        let mut guard = self.cached_token.lock().await;
        *guard = None;
    }

    async fn resolve_token(&self, client: &reqwest::Client) -> Result<String, GitHubRequestError> {
        if let (Some(app_id), Some(installation_id)) =
            (self.settings.app_id, self.settings.installation_id)
        {
            let now = chrono::Utc::now().timestamp();
            {
                let guard = self.cached_token.lock().await;
                if let Some((ref token, expires_at)) = *guard
                    && now + 300 < expires_at
                {
                    return Ok(token.clone());
                }
            }

            let pem = self.load_private_key().await?;
            let jwt = crate::forge::mint_github_app_jwt(app_id, &pem)?;
            let token = crate::forge::exchange_github_installation_token(
                client,
                &self.api_base,
                installation_id,
                &jwt,
            )
            .await?;

            let mut guard = self.cached_token.lock().await;
            *guard = Some((token.clone(), now + 3600));
            return Ok(token);
        }

        if let Some(ref token) = self.settings.api_token
            && !token.trim().is_empty()
        {
            return Ok(token.clone());
        }

        Err("neither GitHub App credentials nor api_token configured"
            .to_string()
            .into())
    }

    async fn resolve_optional_token(&self, client: &reqwest::Client) -> Option<String> {
        if self.settings.app_id.is_some() && self.settings.installation_id.is_some() {
            match self.resolve_token(client).await {
                Ok(token) => return Some(token),
                Err(e) => {
                    warn!(
                        "Failed to resolve GitHub App token for PR polling (falling back to api_token/unauthenticated): {}",
                        e
                    );
                }
            }
        }
        self.settings
            .api_token
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

#[async_trait::async_trait]
impl ForgeClient for GitHubClient {
    fn name(&self) -> &str {
        super::ForgeProvider::name(&super::GitHubForge)
    }

    async fn repositories(&self, checkout: Option<&Path>) -> Vec<String> {
        if !self.settings.repos.is_empty() {
            let mut seen = HashSet::new();
            let mut out = Vec::with_capacity(self.settings.repos.len());
            for raw in &self.settings.repos {
                match crate::forge::normalize_github_repo_slug(raw) {
                    Some(slug) => {
                        if seen.insert(slug.to_ascii_lowercase()) {
                            out.push(slug);
                        }
                    }
                    None => {
                        warn!(
                            "Ignoring invalid forge.repos entry: {}",
                            crate::forge::loggable(raw)
                        );
                    }
                }
            }
            return out;
        }

        if let Some(repo_path) = checkout
            && let Some(detected) = crate::forge::detect_github_repo_from_git_dir(repo_path).await
        {
            return vec![detected];
        }

        Vec::new()
    }

    async fn open_requests(
        &self,
        client: &reqwest::Client,
        repo: &str,
        page: u32,
        per_page: u32,
    ) -> Result<ForgeRequestsPage, String> {
        let mut token = self.resolve_optional_token(client).await;
        let mut result = crate::forge::list_github_open_pull_requests(
            client,
            &self.api_base,
            repo,
            token.as_deref(),
            page,
            per_page,
        )
        .await;

        if let Err(ref e) = result
            && e.status == Some(reqwest::StatusCode::UNAUTHORIZED)
            && token.is_some()
        {
            warn!(
                "GitHub pulls API returned 401 for {}; invalidating cached token and retrying",
                repo
            );
            self.invalidate_cached_token().await;
            token = self.resolve_optional_token(client).await;
            result = crate::forge::list_github_open_pull_requests(
                client,
                &self.api_base,
                repo,
                token.as_deref(),
                page,
                per_page,
            )
            .await;
            if let Err(ref e2) = result
                && e2.status == Some(reqwest::StatusCode::UNAUTHORIZED)
                && token.is_some()
            {
                result = crate::forge::list_github_open_pull_requests(
                    client,
                    &self.api_base,
                    repo,
                    None,
                    page,
                    per_page,
                )
                .await;
            }
        }

        result.map_err(|e| e.to_string())
    }

    async fn feedback(
        &self,
        client: &reqwest::Client,
        repo: &str,
        number: i64,
    ) -> Result<Vec<ForgeFetchedComment>, String> {
        let token = self.resolve_optional_token(client).await;
        super::fetch_github_pr_feedback(
            client,
            &self.api_base,
            repo,
            number,
            token.as_deref(),
            self.settings.bot_login.as_deref(),
        )
        .await
    }

    async fn post_summary(
        &self,
        client: &reqwest::Client,
        repo: &str,
        number: i64,
        body: &str,
    ) -> Result<u16, DeliveryFailure> {
        let token = self.resolve_token(client).await.map_err(delivery_failure)?;
        let result =
            super::post_github_pr_comment(client, &self.api_base, repo, number, &token, body).await;
        if result
            .as_ref()
            .is_err_and(|e| e.status == Some(reqwest::StatusCode::UNAUTHORIZED))
        {
            self.invalidate_cached_token().await;
        }
        result.map_err(delivery_failure)
    }
}

fn delivery_failure(error: GitHubRequestError) -> DeliveryFailure {
    match error.status {
        Some(reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::UNPROCESSABLE_ENTITY) => {
            DeliveryFailure::Permanent(error.message)
        }
        _ => DeliveryFailure::Retryable(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refreshes_installation_token_only_after_an_unauthorized_post() {
        use axum::{
            Json, Router,
            http::{HeaderMap, StatusCode},
            routing::post,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let exchanges = Arc::new(AtomicUsize::new(0));
        let counter = exchanges.clone();
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route("/app/installations/21/access_tokens", post(move || {
                let counter = counter.clone();
                async move { Json(serde_json::json!({"token": format!("token-{}", counter.fetch_add(1, Ordering::SeqCst))})) }
            }))
            .route("/repos/org/repo/issues/{number}/comments", post(move |axum::extract::Path(number): axum::extract::Path<u32>, headers: HeaderMap| {
                let send = send.clone();
                async move {
                    send.send(headers.get("authorization").cloned()).unwrap();
                    match number {
                        1 => (StatusCode::SERVICE_UNAVAILABLE, "upstream reported 401 Unauthorized"),
                        2 => (StatusCode::UNAUTHORIZED, "expired"),
                        _ => (StatusCode::CREATED, ""),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut settings = crate::settings::Settings::new().unwrap().forge;
        settings.app_id = Some(7);
        settings.installation_id = Some(21);
        settings.app_private_key =
            Some(include_str!("../../tests/fixtures/github-app-test.pem").into());
        let adapter = GitHubClient::new(settings, Some(&format!("http://{addr}")));
        let client = reqwest::Client::new();
        for number in [1, 2] {
            assert!(matches!(
                adapter
                    .post_summary(&client, "org/repo", number, "summary")
                    .await,
                Err(DeliveryFailure::Retryable(_))
            ));
        }
        assert!(matches!(
            adapter
                .post_summary(&client, "org/repo", 3, "summary")
                .await,
            Ok(201)
        ));
        for expected in ["Bearer token-0", "Bearer token-0", "Bearer token-1"] {
            assert_eq!(received.try_recv().unwrap().unwrap(), expected);
        }
        assert_eq!(exchanges.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn temporary_post_failure_remains_retryable_regardless_of_body() {
        let app = axum::Router::new().route(
            "/repos/org/repo/issues/1/comments",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "mirror reported 404 Not Found",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut settings = crate::settings::Settings::new().unwrap().forge;
        settings.api_token = Some("test-token".into());
        let adapter = GitHubClient::new(settings, Some(&format!("http://{addr}")));
        assert!(matches!(
            adapter
                .post_summary(&reqwest::Client::new(), "org/repo", 1, "summary")
                .await,
            Err(DeliveryFailure::Retryable(_))
        ));
        server.abort();
    }
}
