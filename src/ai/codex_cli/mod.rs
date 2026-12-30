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

//! Run reviews through the authenticated local Codex app-server daemon.

mod daemon;
mod protocol;
mod usage;
mod warm_gate;

pub use protocol::shutdown;
use usage::{Attempt, Tokens};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration as StdDuration;
use tokio::sync::OnceCell;
use tokio::time::Instant;
use tracing::{info, warn};

use super::claude_cli::log_and_redact_stderr;
use crate::ai::{
    AiErrorClass, AiProvider, AiRequest, AiResponse, AiResponseProvenance, AiUsage,
    ProviderCapabilities, cache_identity_with, classify_ai_error, get_log_prefix, wait_trace::Wait,
};
use crate::settings::{CodexCliModelOverride, CodexCliSettings, CodexCyberAccess};
use crate::utils::redact_secret;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "camelCase")]
enum CyberTier {
    Standard,
    DaybreakBlue,
    DaybreakRed,
}

impl CyberTier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::DaybreakBlue => "daybreak_blue",
            Self::DaybreakRed => "daybreak_red",
        }
    }
}

#[derive(Debug, Clone)]
struct CodexRoute {
    model: String,
    effort: Option<String>,
    default_effort: Option<String>,
    enable_experimental_api: bool,
    requested_tier: CodexCyberAccess,
    cyber_tier: CyberTier,
    pass_cyber_tier: bool,
    /// Advertised context window for this route's model. Only the primary
    /// route's value is surfaced through `ProviderCapabilities`; the daemon
    /// enforces the real limit.
    context_window: usize,
}

type ModelCatalog = HashMap<String, CyberTier>;

#[derive(Default)]
struct ModelSnapshot {
    tiers: ModelCatalog,
    default_efforts: HashMap<String, String>,
    context_windows: HashMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteRejectionKind {
    CyberPolicy,
    ModelReported,
}

impl RouteRejectionKind {
    fn label(self) -> &'static str {
        match self {
            Self::CyberPolicy => "cybersecurity rejection",
            Self::ModelReported => "model-reported non-completion",
        }
    }
}

#[derive(Debug)]
struct RouteRejection {
    kind: RouteRejectionKind,
    message: String,
    usage: Option<AiUsage>,
    undelivered_tool: bool,
}

impl std::fmt::Display for RouteRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for RouteRejection {}

pub(crate) fn is_incomplete_error(error: &anyhow::Error) -> bool {
    error.is::<RouteRejection>()
        || error
            .downcast_ref::<crate::ai::RemoteAiError>()
            .is_some_and(|remote| remote.terminal_non_completion)
}

pub struct CodexCliProvider {
    connector: daemon::Connector,
    routes: Arc<Mutex<Vec<CodexRoute>>>,
    /// Pace a shared cache-cold prompt prefix once across all patches in a
    /// local review, without restricting unrelated stages or follow-ups.
    warm_gate: Arc<warm_gate::WarmGate>,
    /// Catalog-advertised access is retained for actionable refusal errors.
    /// It is a suggestion source, not permission to switch routes implicitly.
    available_models: Mutex<Vec<(String, CyberTier)>>,
    /// An in-flight lookup belongs to the review, not its first waiting stage.
    catalog_refresh: tokio::sync::Mutex<daemon::CatalogRefresh>,
    /// A provider is scoped to one review run. Resolve its live model catalog
    /// once and share the resulting routes across all of that run's stages.
    prepared: OnceCell<()>,
    /// The response cache asks which model answered immediately after each
    /// completed turn. This is provenance only; every turn starts on the
    /// primary model, even if an earlier turn needed a fallback.
    response_routes: Mutex<HashMap<uuid::Uuid, (usize, AiResponseProvenance, Instant)>>,
    /// Per-model metadata overrides from `[ai.codex_cli]`, consulted before
    /// the live catalog for context window and cyber tier resolution.
    model_overrides: Vec<CodexCliModelOverride>,
}

const STAGE_IDLE_TTL: StdDuration = StdDuration::from_secs(12 * 60 * 60);

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl CodexCliProvider {
    pub fn new(model: String, settings: Option<&CodexCliSettings>) -> Self {
        let requested = settings.map(|s| s.cyber_access_program).unwrap_or_default();
        let enable_experimental_api = settings.is_some_and(|s| !s.fallbacks.is_empty());
        let model_overrides = settings
            .map(|s| s.model_overrides.clone())
            .unwrap_or_default();
        // An explicit route tier (top-level `cyber_access_program`,
        // including its SASHIKO__AI__CODEX_CLI__CYBER_ACCESS_PROGRAM
        // environment override) wins over a per-model override. The override
        // pins a tier only when the route would otherwise resolve it from the
        // catalog, so explicit tiers and environment overrides take effect.
        let primary_tier = if requested == CodexCyberAccess::Auto {
            override_tier(&model, &model_overrides).unwrap_or(requested)
        } else {
            requested
        };
        let primary_window = resolved_context_window(&model, &HashMap::new(), &model_overrides);
        let mut routes = vec![CodexRoute {
            requested_tier: primary_tier,
            cyber_tier: initial_tier(primary_tier),
            pass_cyber_tier: primary_tier != CodexCyberAccess::Auto,
            model,
            effort: settings.and_then(|s| s.effort.clone()),
            default_effort: None,
            enable_experimental_api,
            context_window: primary_window,
        }];
        if let Some(settings) = settings {
            routes.extend(settings.fallbacks.iter().map(|fallback| {
                let requested_tier = if fallback.cyber_access_program == CodexCyberAccess::Auto {
                    override_tier(&fallback.model, &model_overrides)
                        .unwrap_or(fallback.cyber_access_program)
                } else {
                    fallback.cyber_access_program
                };
                CodexRoute {
                    requested_tier,
                    cyber_tier: initial_tier(requested_tier),
                    pass_cyber_tier: requested_tier != CodexCyberAccess::Auto,
                    model: fallback.model.clone(),
                    effort: fallback.effort.clone(),
                    default_effort: None,
                    enable_experimental_api,
                    context_window: resolved_context_window(
                        &fallback.model,
                        &HashMap::new(),
                        &model_overrides,
                    ),
                }
            }));
        }
        Self {
            connector: daemon::Connector::new(settings.is_none_or(|s| s.auto_start)),
            routes: Arc::new(Mutex::new(routes)),
            warm_gate: Arc::new(warm_gate::WarmGate::default()),
            available_models: Mutex::new(Vec::new()),
            catalog_refresh: Default::default(),
            prepared: OnceCell::new(),
            response_routes: Mutex::new(HashMap::new()),
            model_overrides,
        }
    }

    async fn prepare_routes(&self) -> Result<()> {
        self.prepared
            .get_or_try_init(|| async {
                let snapshot = self
                    .model_catalog()
                    .await
                    .context("codex-cli: cannot read Codex model catalog")?;
                let mut routes = lock_unpoisoned(&self.routes);
                for route in routes.iter_mut() {
                    let tier = resolve_tier(&route.model, route.requested_tier, &snapshot.tiers);
                    route.pass_cyber_tier = tier.is_some();
                    route.cyber_tier = tier.unwrap_or(CyberTier::Standard);
                    route.default_effort = snapshot.default_efforts.get(&route.model).cloned();
                    route.context_window = resolved_context_window(
                        &route.model,
                        &snapshot.context_windows,
                        &self.model_overrides,
                    );
                }
                *lock_unpoisoned(&self.available_models) = available_cyber_models(&snapshot.tiers);
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    fn recorded_response(&self, id: Option<uuid::Uuid>) -> Option<(usize, AiResponseProvenance)> {
        let id = id?;
        let mut recorded = lock_unpoisoned(&self.response_routes);
        let now = Instant::now();
        if let Some((index, provenance, last_used)) = recorded.get_mut(&id)
            && now.duration_since(*last_used) < STAGE_IDLE_TTL
        {
            *last_used = now;
            return Some((*index, provenance.clone()));
        }
        recorded.remove(&id);
        None
    }

    fn last_response_route(&self, id: Option<uuid::Uuid>) -> usize {
        self.recorded_response(id).map_or(0, |(index, _)| index)
    }

    fn record_response_route(
        &self,
        id: Option<uuid::Uuid>,
        index: usize,
        usage_by_model: Vec<(String, AiUsage)>,
    ) {
        if let Some(id) = id {
            let provenance = AiResponseProvenance {
                answer_model: lock_unpoisoned(&self.routes)[index].model.clone(),
                usage_by_model,
            };
            let mut recorded = lock_unpoisoned(&self.response_routes);
            let now = Instant::now();
            // Completed stages have fresh UUIDs that may never be looked up again.
            recorded.retain(|_, (_, _, last_used)| now.duration_since(*last_used) < STAGE_IDLE_TTL);
            recorded.insert(id, (index, provenance, now));
        }
    }
}

#[async_trait]
impl AiProvider for CodexCliProvider {
    async fn prepare(&self) -> Result<()> {
        if let Err(err) = self.prepare_routes().await {
            warn!("{}{}", get_log_prefix(), redact_secret(&format!("{err:#}")));
        }
        Ok(())
    }

    async fn prepare_cache(&self) -> Result<()> {
        // Explicit routes already have their final cache identity. Defer
        // the catalog used for suggestions until an actual cache miss.
        let needs_catalog = {
            let routes = lock_unpoisoned(&self.routes);
            routes
                .iter()
                .any(|r| r.requested_tier == CodexCyberAccess::Auto)
                || (routes.len() > 1 && routes.iter().any(|r| r.effort.is_none()))
        };
        if needs_catalog {
            // Do not key a response on temporary defaults that a retry
            // could replace between a cache miss and the live turn.
            self.prepare_routes().await?;
        }
        Ok(())
    }

    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        // The limiter prepares before admission. If a failed lookup's
        // cooldown expired in the queue, don't retry with a permit held.
        if crate::ai::concurrency_limited_provider::retain_admission().is_none() {
            self.prepare().await?;
        }
        let routes = lock_unpoisoned(&self.routes).clone();
        let request = Arc::new(request);
        let mut index = 0;
        let usage = usage::RequestUsage::new();
        loop {
            let daemon = Wait::new("daemon_resolve", request.conversation_id)
                .run(self.connector.resolve())
                .await?;
            let turn = daemon.take_turn(&request, index);
            index = turn.index;
            let route = &routes[index];
            let (waited, warm_group) = if index == 0 {
                warm_gate::current_admission(route)
            } else {
                (StdDuration::ZERO, None)
            };
            let mut attempt = Attempt::new(route, &request);
            attempt.has_next_route = index + 1 < routes.len();
            usage.track(&mut attempt);
            attempt.warm_wait_ms = waited.as_millis();
            attempt.warm_group = warm_group;
            let result = daemon
                .generate(&self.connector, route, request.clone(), turn, attempt)
                .await;
            if index == 0 {
                let warmed = match &result {
                    Ok(_) => true,
                    Err(error) => error
                        .downcast_ref::<RouteRejection>()
                        .and_then(|rejection| rejection.usage.as_ref())
                        .is_some_and(|usage| usage.prompt_tokens > 0),
                };
                warm_gate::finish_primary(route, &request, warmed);
            }
            match result {
                Ok(mut response) => {
                    let usage_by_model = usage.finish(&mut response);
                    self.record_response_route(request.conversation_id, index, usage_by_model);
                    return Ok(response);
                }
                Err(error) => {
                    let rejection = match error.downcast::<RouteRejection>() {
                        Ok(rejection) => rejection,
                        Err(error) => {
                            if index > 0
                                && matches!(
                                    classify_ai_error(&error),
                                    AiErrorClass::RateLimit { .. } | AiErrorClass::Transient { .. }
                                )
                            {
                                // Backoff would restart the request from scratch. Keep
                                // the diagnostic without propagating its retry class.
                                return Err(anyhow::anyhow!("{error:#}")).context(
                                    "Codex fallback failed; cannot retry on a new thread",
                                );
                            }
                            return Err(error);
                        }
                    };
                    // Cyber tiers are access programs, not a total ordering
                    // of model refusal behavior. Try each configured route
                    // once in order, including another model at the same tier.
                    let next = (index + 1 < routes.len()).then_some(index + 1);
                    let Some(next) = next else {
                        let suggestions = if rejection.kind == RouteRejectionKind::CyberPolicy {
                            higher_tier_suggestions(
                                route,
                                &routes,
                                &lock_unpoisoned(&self.available_models),
                            )
                        } else {
                            Vec::new()
                        };
                        let outcome = match rejection.kind {
                            RouteRejectionKind::CyberPolicy => "rejected the request",
                            RouteRejectionKind::ModelReported => "reported an incomplete review",
                        };
                        let mut message = format!(
                            "no further configured Codex fallback after {} {outcome}",
                            route.model
                        );
                        if !suggestions.is_empty() {
                            message.push_str(&format!(
                                "; the refreshed model catalog advertises higher-tier access for: {}. Configure a candidate under [[ai.codex_cli.fallbacks]] (its cyber tier defaults to auto). Catalog access does not guarantee the review will be accepted",
                                suggestions.join(", ")
                            ));
                            warn!("{}codex-cli: {message}", get_log_prefix());
                        }
                        return Err(rejection).context(message);
                    };
                    if request.conversation_id.is_none() {
                        return Err(rejection)
                            .context("Codex fallback requires a stage conversation ID");
                    }
                    info!(
                        "{}codex-cli: {} on {} ({}); retrying this turn on {} ({})",
                        get_log_prefix(),
                        rejection.kind.label(),
                        route.model,
                        if route.pass_cyber_tier {
                            route.cyber_tier.as_str()
                        } else {
                            "account default"
                        },
                        routes[next].model,
                        if routes[next].pass_cyber_tier {
                            routes[next].cyber_tier.as_str()
                        } else {
                            "account default"
                        }
                    );
                    index = next;
                }
            }
        }
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        let routes = lock_unpoisoned(&self.routes);
        ProviderCapabilities {
            model_name: routes[0].model.clone(),
            // The window override is advertised for the primary model only;
            // fallback windows are resolved but not surfaced here.
            context_window_size: routes[0].context_window,
        }
    }

    fn wrap_before_dispatch(
        &self,
        inner: Arc<dyn AiProvider>,
        budget: Option<Arc<dyn crate::ai::backoff_provider::RetryBudget>>,
    ) -> Arc<dyn AiProvider> {
        Arc::new(warm_gate::ColdPrefixGateProvider::new(
            inner,
            Arc::clone(&self.warm_gate),
            Arc::clone(&self.routes),
            budget,
        ))
    }

    fn cache_identity(&self) -> String {
        // The whole resolved route chain shapes a response. Changing a
        // fallback's model, effort, or effective cyber tier must miss cache
        // entries written under the old configuration.
        let routes = lock_unpoisoned(&self.routes);
        let primary_model = routes[0].model.clone();
        let mut identity_routes = routes
            .iter()
            .map(|r| {
                serde_json::json!({
                    "model": r.model,
                    "effort": r.effort,
                    "default_effort": if routes.len() > 1 && r.effort.is_none() { r.default_effort.as_deref() } else { None },
                    "cyber_access_program": r.cyber_tier.as_str(),
                    "cyber_tier_passed": r.pass_cyber_tier,
                })
            })
            .collect::<Value>();
        identity_routes.sort_all_objects();
        cache_identity_with(
            &primary_model,
            &[
                ("codex_cli_routes", Some(&identity_routes.to_string())),
                ("transport", self.cache_transport()),
            ],
        )
    }

    fn cache_transport(&self) -> Option<&'static str> {
        // Cached answers bypass the daemon's non-completion checks.
        Some("daemon-native-tools-v7")
    }

    fn response_model(&self, request: &AiRequest) -> String {
        let index = self.last_response_route(request.conversation_id);
        lock_unpoisoned(&self.routes)[index].model.clone()
    }

    fn response_provenance(&self, request: &AiRequest) -> Option<AiResponseProvenance> {
        self.recorded_response(request.conversation_id)
            .map(|(_, provenance)| provenance)
    }
}

/// HTTP 403 alone does not establish a cybersecurity-policy refusal: it also
/// covers login, quota, and transport failures, which must remain visible.
fn is_cyber_policy_rejection(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("content was flagged for possible cybersecurity risk")
}

fn is_cyber_tier_substitution(message: &str) -> bool {
    message.contains("`access_programs.cyber`") || message.contains("`cyber_access_program`")
}

fn initial_tier(requested: CodexCyberAccess) -> CyberTier {
    match requested {
        CodexCyberAccess::Auto | CodexCyberAccess::Standard => CyberTier::Standard,
        CodexCyberAccess::DaybreakBlue => CyberTier::DaybreakBlue,
        CodexCyberAccess::DaybreakRed => CyberTier::DaybreakRed,
    }
}

fn resolve_tier(
    model: &str,
    requested: CodexCyberAccess,
    catalog: &ModelCatalog,
) -> Option<CyberTier> {
    if requested != CodexCyberAccess::Auto {
        return Some(initial_tier(requested));
    }
    let tier = catalog.get(model).copied();
    if tier.is_none() {
        warn!(
            "{}codex-cli: no access-program catalog entry for {model}; leaving the Codex account default in effect. Set cyber_access_program explicitly to override",
            get_log_prefix()
        );
    }
    tier
}

/// Fallback context window advertised via `ProviderCapabilities` when neither
/// a per-model override nor the Codex model catalog reports one. The daemon
/// enforces the real limit; Codex's `model/list` currently omits the window.
const DEFAULT_CONTEXT_WINDOW: usize = 200_000;

/// Resolve the context window to advertise for a model: an explicit
/// `model_overrides` context_window wins when set, then the value the Codex
/// model catalog reports (when `model/list` carries one), then the built-in
/// fallback.
fn resolved_context_window(
    model: &str,
    catalog: &HashMap<String, usize>,
    overrides: &[CodexCliModelOverride],
) -> usize {
    override_for(model, overrides)
        .and_then(|o| o.context_window)
        .or_else(|| catalog.get(model).copied())
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

/// The `model_overrides` entry that names `model`, if any.
fn override_for<'a>(
    model: &str,
    overrides: &'a [CodexCliModelOverride],
) -> Option<&'a CodexCliModelOverride> {
    overrides.iter().find(|o| o.model == model)
}

/// The cyber tier a `model_overrides` entry pins for `model`, if any.
fn override_tier(model: &str, overrides: &[CodexCliModelOverride]) -> Option<CodexCyberAccess> {
    override_for(model, overrides).and_then(|o| o.cyber_access_program)
}

fn available_cyber_models(catalog: &ModelCatalog) -> Vec<(String, CyberTier)> {
    let mut models = catalog
        .iter()
        .map(|(model, &tier)| (model.clone(), tier))
        .collect::<Vec<_>>();
    models.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    models
}

fn higher_tier_suggestions(
    rejected: &CodexRoute,
    configured: &[CodexRoute],
    available: &[(String, CyberTier)],
) -> Vec<String> {
    available
        .iter()
        .filter(|(model, tier)| {
            *tier > rejected.cyber_tier
                && !configured
                    .iter()
                    .any(|route| route.model == *model && route.cyber_tier == *tier)
        })
        .map(|(model, tier)| format!("{} ({})", model, tier.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn route(effort: Option<&str>) -> CodexRoute {
        CodexRoute {
            model: "gpt-6.1-sol".to_string(),
            effort: effort.map(str::to_string),
            default_effort: None,
            enable_experimental_api: false,
            requested_tier: CodexCyberAccess::Standard,
            cyber_tier: CyberTier::Standard,
            pass_cyber_tier: true,
            context_window: DEFAULT_CONTEXT_WINDOW,
        }
    }

    fn provider(effort: Option<&str>) -> CodexCliProvider {
        let r = route(effort);
        let mut provider = CodexCliProvider::new(r.model.clone(), None);
        provider.routes = Arc::new(Mutex::new(vec![r]));
        // Unit tests using this helper set their routes directly. A separate
        // test exercises live catalog refresh with a fake app-server.
        provider.prepared.set(()).unwrap();
        provider
    }

    #[test]
    fn cache_identity_tracks_effort() {
        let plain = provider(None);
        let raised = provider(Some("xhigh"));
        assert_ne!(plain.cache_identity(), raised.cache_identity());
    }

    #[test]
    fn cache_identity_sorts_route_keys_but_preserves_route_order() {
        let provider = provider(Some("medium"));
        lock_unpoisoned(&provider.routes).push(route(Some("high")));
        let identity = provider.cache_identity();
        let (_, encoded) = identity.split_once("|codex_cli_routes=").unwrap();
        let routes: Vec<Value> = serde_json::from_str(encoded.split('|').next().unwrap()).unwrap();
        assert_eq!(routes[0]["effort"], "medium");
        assert_eq!(routes[1]["effort"], "high");
        for route in routes {
            assert!(route.as_object().unwrap().keys().is_sorted());
        }
    }

    #[test]
    fn explicit_tier_wins_over_model_catalog() {
        let catalog = ModelCatalog::from([("model".into(), CyberTier::DaybreakRed)]);
        assert_eq!(
            resolve_tier("model", CodexCyberAccess::Standard, &catalog),
            Some(CyberTier::Standard)
        );
        assert_eq!(
            resolve_tier("unknown", CodexCyberAccess::DaybreakBlue, &catalog),
            Some(CyberTier::DaybreakBlue)
        );
        assert_eq!(
            resolve_tier("unknown", CodexCyberAccess::Auto, &catalog),
            None
        );
    }

    #[test]
    fn recommendations_only_name_untried_higher_tier_routes() {
        let catalog = ModelCatalog::from([
            ("astra".into(), CyberTier::DaybreakBlue),
            ("sol".into(), CyberTier::DaybreakBlue),
            ("red".into(), CyberTier::DaybreakRed),
            ("other".into(), CyberTier::Standard),
        ]);
        let available = available_cyber_models(&catalog);
        let standard = CodexRoute {
            model: "astra".into(),
            effort: None,
            default_effort: None,
            enable_experimental_api: false,
            requested_tier: CodexCyberAccess::Standard,
            cyber_tier: CyberTier::Standard,
            pass_cyber_tier: true,
            context_window: DEFAULT_CONTEXT_WINDOW,
        };
        assert_eq!(
            higher_tier_suggestions(&standard, std::slice::from_ref(&standard), &available),
            vec![
                "red (daybreak_red)",
                "astra (daybreak_blue)",
                "sol (daybreak_blue)"
            ]
        );
        let configured_blue = CodexRoute {
            model: "sol".into(),
            cyber_tier: CyberTier::DaybreakBlue,
            ..standard.clone()
        };
        assert_eq!(
            higher_tier_suggestions(&standard, &[standard.clone(), configured_blue], &available),
            vec!["red (daybreak_red)", "astra (daybreak_blue)"]
        );
    }

    #[test]
    fn only_cyber_policy_refusals_change_routes() {
        assert!(is_cyber_policy_rejection(
            "This content was flagged for possible cybersecurity risk."
        ));
        assert!(!is_cyber_policy_rejection(
            "unexpected status 403 Forbidden: Unknown error"
        ));
        assert!(!is_cyber_policy_rejection(
            "Daybreak is unavailable for model astra"
        ));
    }

    #[test]
    fn response_provenance_is_stage_scoped_and_effort_is_per_route() {
        let provider = provider(Some("medium"));
        let mut routes = provider.routes.lock().unwrap();
        routes.push(CodexRoute {
            model: "same-tier".into(),
            effort: Some("high".into()),
            default_effort: None,
            enable_experimental_api: false,
            requested_tier: CodexCyberAccess::Standard,
            cyber_tier: CyberTier::Standard,
            pass_cyber_tier: true,
            context_window: DEFAULT_CONTEXT_WINDOW,
        });
        routes.push(CodexRoute {
            model: "blue".into(),
            effort: Some("max".into()),
            default_effort: None,
            enable_experimental_api: false,
            requested_tier: CodexCyberAccess::DaybreakBlue,
            cyber_tier: CyberTier::DaybreakBlue,
            pass_cyber_tier: true,
            context_window: DEFAULT_CONTEXT_WINDOW,
        });
        assert_eq!(routes[1].cyber_tier, routes[0].cyber_tier);
        let blue_route = routes[2].clone();
        drop(routes);
        let stage_a = uuid::Uuid::new_v4();
        let stage_b = uuid::Uuid::new_v4();
        provider.record_response_route(Some(stage_a), 2, Vec::new());
        assert_eq!(provider.last_response_route(Some(stage_a)), 2);
        assert_eq!(provider.last_response_route(Some(stage_b)), 0);
        assert_eq!(
            provider.response_model(&AiRequest {
                conversation_id: Some(stage_a),
                ..AiRequest::default()
            }),
            "blue"
        );
        assert_eq!(
            provider.response_model(&AiRequest {
                conversation_id: Some(stage_b),
                ..AiRequest::default()
            }),
            "gpt-6.1-sol"
        );
        assert_eq!(blue_route.effort.as_deref(), Some("max"));
    }

    #[tokio::test(start_paused = true)]
    async fn recording_a_response_prunes_idle_stages_but_keeps_recently_used_ones() {
        let provider = provider(None);
        let idle = uuid::Uuid::new_v4();
        let active = uuid::Uuid::new_v4();
        let new = uuid::Uuid::new_v4();
        provider.record_response_route(Some(idle), 0, Vec::new());
        provider.record_response_route(Some(active), 0, Vec::new());

        tokio::time::advance(STAGE_IDLE_TTL / 2).await;
        assert!(provider.recorded_response(Some(active)).is_some());
        tokio::time::advance(STAGE_IDLE_TTL / 2).await;
        provider.record_response_route(Some(new), 0, Vec::new());

        // Looking up the idle stage through recorded_response would remove it.
        let recorded = lock_unpoisoned(&provider.response_routes);
        assert!(!recorded.contains_key(&idle));
        assert!(recorded.contains_key(&active));
        assert!(recorded.contains_key(&new));
    }

    #[test]
    fn response_provenance_survives_large_review() {
        let provider = provider(None);
        for stage in 0..=4096 {
            provider.record_response_route(Some(uuid::Uuid::from_u128(stage)), 0, Vec::new());
        }
        assert!(
            provider
                .recorded_response(Some(uuid::Uuid::from_u128(0)))
                .is_some()
        );
    }

    #[test]
    fn fallback_configuration_has_independent_effort_and_default_auto_tier() {
        let cfg: CodexCliSettings = toml::from_str(
            r#"effort = "medium"
[[fallbacks]]
model = "gpt-6-sol"
effort = "high"
"#,
        )
        .unwrap();
        assert_eq!(cfg.effort.as_deref(), Some("medium"));
        assert_eq!(cfg.cyber_access_program, CodexCyberAccess::Auto);
        assert_eq!(cfg.fallbacks[0].effort.as_deref(), Some("high"));
        assert_eq!(
            cfg.fallbacks[0].cyber_access_program,
            CodexCyberAccess::Auto
        );
    }

    #[test]
    fn context_window_override_beats_a_missing_catalog_entry() {
        let catalog = HashMap::new();
        let overrides = vec![CodexCliModelOverride {
            model: "gpt-6.3-astra".to_string(),
            context_window: Some(500_000),
            cyber_access_program: None,
        }];
        assert_eq!(
            resolved_context_window("gpt-6.3-astra", &catalog, &overrides),
            500_000
        );
    }

    #[test]
    fn context_window_override_beats_a_catalog_entry() {
        let catalog = HashMap::from([("gpt-6.3-astra".to_string(), 272_000)]);
        let overrides = vec![CodexCliModelOverride {
            model: "gpt-6.3-astra".to_string(),
            context_window: Some(500_000),
            cyber_access_program: None,
        }];
        assert_eq!(
            resolved_context_window("gpt-6.3-astra", &catalog, &overrides),
            500_000
        );
    }

    #[test]
    fn missing_override_and_catalog_entry_falls_back_to_the_default() {
        let catalog = HashMap::new();
        assert_eq!(
            resolved_context_window("gpt-6.3-astra", &catalog, &[]),
            DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn catalog_window_applies_without_an_override() {
        let catalog = HashMap::from([("gpt-6.3-astra".to_string(), 272_000)]);
        assert_eq!(
            resolved_context_window("gpt-6.3-astra", &catalog, &[]),
            272_000
        );
    }

    #[test]
    fn explicit_top_level_tier_wins_over_a_per_model_auto_override() {
        let settings = CodexCliSettings {
            auto_start: false,
            effort: None,
            cyber_access_program: CodexCyberAccess::Standard,
            fallbacks: vec![],
            model_overrides: vec![CodexCliModelOverride {
                model: "gpt-6.3-astra".to_string(),
                context_window: Some(500_000),
                cyber_access_program: Some(CodexCyberAccess::Auto),
            }],
        };
        let provider = CodexCliProvider::new("gpt-6.3-astra".to_string(), Some(&settings));
        let routes = lock_unpoisoned(&provider.routes);
        assert_eq!(routes[0].requested_tier, CodexCyberAccess::Standard);
        assert!(routes[0].pass_cyber_tier);
    }

    #[test]
    fn per_model_cyber_override_applies_when_the_top_level_tier_is_auto() {
        let settings = CodexCliSettings {
            auto_start: false,
            effort: None,
            cyber_access_program: CodexCyberAccess::Auto,
            fallbacks: vec![],
            model_overrides: vec![CodexCliModelOverride {
                model: "gpt-6.3-astra".to_string(),
                context_window: Some(500_000),
                cyber_access_program: Some(CodexCyberAccess::DaybreakBlue),
            }],
        };
        let provider = CodexCliProvider::new("gpt-6.3-astra".to_string(), Some(&settings));
        let routes = lock_unpoisoned(&provider.routes);
        assert_eq!(routes[0].requested_tier, CodexCyberAccess::DaybreakBlue);
        assert_eq!(routes[0].cyber_tier, CyberTier::DaybreakBlue);
    }

    #[test]
    fn per_model_cyber_override_applies_only_when_the_route_tier_is_auto() {
        let settings = CodexCliSettings {
            auto_start: false,
            effort: None,
            cyber_access_program: CodexCyberAccess::Standard,
            fallbacks: vec![
                crate::settings::CodexCliFallback {
                    model: "gpt-6-sol".to_string(),
                    effort: None,
                    cyber_access_program: CodexCyberAccess::DaybreakRed,
                },
                crate::settings::CodexCliFallback {
                    model: "gpt-7-sol".to_string(),
                    effort: None,
                    cyber_access_program: CodexCyberAccess::Auto,
                },
            ],
            model_overrides: vec![
                CodexCliModelOverride {
                    model: "gpt-6.3-astra".to_string(),
                    context_window: Some(500_000),
                    cyber_access_program: Some(CodexCyberAccess::DaybreakBlue),
                },
                CodexCliModelOverride {
                    model: "gpt-6-sol".to_string(),
                    context_window: None,
                    cyber_access_program: Some(CodexCyberAccess::DaybreakBlue),
                },
                CodexCliModelOverride {
                    model: "gpt-7-sol".to_string(),
                    context_window: Some(400_000),
                    cyber_access_program: Some(CodexCyberAccess::DaybreakBlue),
                },
            ],
        };
        let provider = CodexCliProvider::new("gpt-6.3-astra".to_string(), Some(&settings));
        let routes = lock_unpoisoned(&provider.routes);
        // The primary model has an explicit top-level tier, so the override
        // tier does not apply; the window override still does.
        assert_eq!(routes[0].requested_tier, CodexCyberAccess::Standard);
        assert_eq!(routes[0].cyber_tier, CyberTier::Standard);
        assert_eq!(routes[0].context_window, 500_000);
        // A fallback with an explicit tier keeps it even when an override
        // names a conflicting tier for the same model.
        assert_eq!(routes[1].model, "gpt-6-sol");
        assert_eq!(routes[1].requested_tier, CodexCyberAccess::DaybreakRed);
        assert_eq!(routes[1].cyber_tier, CyberTier::DaybreakRed);
        // A fallback whose own tier is auto adopts the override tier, and its
        // window override applies too.
        assert_eq!(routes[2].model, "gpt-7-sol");
        assert_eq!(routes[2].requested_tier, CodexCyberAccess::DaybreakBlue);
        assert_eq!(routes[2].cyber_tier, CyberTier::DaybreakBlue);
        assert_eq!(routes[2].context_window, 400_000);
    }

    #[test]
    fn missing_override_window_falls_back_to_the_catalog() {
        let catalog = HashMap::from([("gpt-6.3-astra".to_string(), 272_000)]);
        let overrides = vec![CodexCliModelOverride {
            model: "gpt-6.3-astra".to_string(),
            context_window: None,
            cyber_access_program: None,
        }];
        assert_eq!(
            resolved_context_window("gpt-6.3-astra", &catalog, &overrides),
            272_000
        );
    }
}
