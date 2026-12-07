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

use super::{DeliveryFailure, ForgeClient, ForgeFetchedComment, ForgeRequestsPage};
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

    async fn resolve_token(&self, client: &reqwest::Client) -> Result<String, String> {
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

        Err("neither GitHub App credentials nor api_token configured".to_string())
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
            && e.contains("401 Unauthorized")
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
                && e2.contains("401 Unauthorized")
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

        result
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
            .is_err_and(|e| e.contains("401 Unauthorized"))
        {
            self.invalidate_cached_token().await;
        }
        result.map_err(delivery_failure)
    }
}

fn delivery_failure(error: String) -> DeliveryFailure {
    if error.contains("404 Not Found") || error.contains("422 Unprocessable") {
        DeliveryFailure::Permanent(error)
    } else {
        DeliveryFailure::Retryable(error)
    }
}
