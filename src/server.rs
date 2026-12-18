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

use crate::access::{BugAccess, OptionalPrincipal, Principal, SectionTitle};
use crate::api::*;
use crate::baseline::CommitId;
use crate::db::Database;
use crate::events::{Event, MessageSource};
use crate::fetcher::FetchRequest;
use crate::mbox::LoreMboxClient;
use axum::{
    Json, Router,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Redirect},
    routing::{get, get_service, post},
};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{debug, error, info, warn};

use std::time::{Duration, Instant};
use tokio::sync::RwLock;

struct CachedValue<T> {
    value: T,
    timestamp: Instant,
}

struct AsyncCache<T> {
    inner: RwLock<Option<CachedValue<T>>>,
    ttl: Duration,
}

impl<T: Clone> AsyncCache<T> {
    fn new(ttl: Duration) -> Self {
        Self {
            inner: RwLock::new(None),
            ttl,
        }
    }

    async fn get_or_fetch<F, Fut, E>(&self, fetch: F) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        if let Some(cached) = self.inner.read().await.as_ref()
            && cached.timestamp.elapsed() < self.ttl
        {
            return Ok(cached.value.clone());
        }

        let mut write_guard = self.inner.write().await;
        if let Some(cached) = write_guard.as_ref()
            && cached.timestamp.elapsed() < self.ttl
        {
            return Ok(cached.value.clone());
        }

        let value = fetch().await?;
        *write_guard = Some(CachedValue {
            value: value.clone(),
            timestamp: Instant::now(),
        });
        Ok(value)
    }

    async fn invalidate(&self) {
        *self.inner.write().await = None;
    }
}

struct AsyncMapCache<K, V> {
    inner: RwLock<std::collections::HashMap<K, CachedValue<V>>>,
    ttl: Duration,
    max_entries: Option<usize>,
}

impl<K: std::hash::Hash + Eq + Clone, V: Clone> AsyncMapCache<K, V> {
    fn new(ttl: Duration) -> Self {
        Self {
            inner: RwLock::new(std::collections::HashMap::new()),
            ttl,
            max_entries: None,
        }
    }

    fn new_bounded(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: RwLock::new(std::collections::HashMap::new()),
            ttl,
            max_entries: Some(max_entries.max(1)),
        }
    }

    async fn get_or_fetch<F, Fut, E>(&self, key: K, fetch: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<V, E>>,
    {
        self.get_or_fetch_if(key, fetch, |_| true).await
    }

    async fn get_or_fetch_if<F, Fut, E, P>(&self, key: K, fetch: F, should_cache: P) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<V, E>>,
        P: FnOnce(&V) -> bool,
    {
        if let Some(cached) = self.inner.read().await.get(&key)
            && cached.timestamp.elapsed() < self.ttl
        {
            return Ok(cached.value.clone());
        }

        let mut write_guard = self.inner.write().await;
        if let Some(cached) = write_guard.get(&key)
            && cached.timestamp.elapsed() < self.ttl
        {
            return Ok(cached.value.clone());
        }

        let value = fetch().await?;
        if should_cache(&value) {
            if let Some(cap) = self.max_entries
                && write_guard.len() >= cap
            {
                let ttl = self.ttl;
                write_guard.retain(|_, v| v.timestamp.elapsed() < ttl);
                if write_guard.len() >= cap
                    && let Some(oldest_key) = write_guard
                        .iter()
                        .min_by_key(|(_, v)| v.timestamp)
                        .map(|(k, _)| k.clone())
                {
                    write_guard.remove(&oldest_key);
                }
            }
            write_guard.insert(
                key,
                CachedValue {
                    value: value.clone(),
                    timestamp: Instant::now(),
                },
            );
        }
        Ok(value)
    }
}

/// In-process rate limiter for sign-in link requests.
///
/// Limits:
/// Hard caps on tracked rate-limiter keys to prevent unbounded heap growth.
const SIGN_IN_MAX_EMAIL_LEN: usize = 320;
const SIGN_IN_MAX_TRACKED_IPS: usize = 4_096;
const SIGN_IN_MAX_TRACKED_ADDRESSES: usize = 4_096;

/// Rate limiter for magic sign-in links:
/// - Per address: 3 requests per 15 minutes, 10 requests per 24 hours (caps mail bombs)
/// - Per source IP: 10 requests per 15 minutes (caps enumeration sweeps)
/// - Global: 100 eligible outbound requests per 1 hour (caps total outbound login mail)
#[derive(Default)]
pub struct SignInLinkRateLimiter {
    state: std::sync::Mutex<SignInLinkRateLimiterState>,
}

#[derive(Default)]
struct SignInLinkRateLimiterState {
    per_address: std::collections::HashMap<String, Vec<Instant>>,
    per_ip: std::collections::HashMap<String, Vec<Instant>>,
    global: Vec<Instant>,
}

fn evict_bucket_map_if_full(
    map: &mut std::collections::HashMap<String, Vec<Instant>>,
    now: Instant,
    window: Duration,
    max_keys: usize,
) {
    if map.len() < max_keys {
        return;
    }
    map.retain(|_, attempts| {
        attempts.retain(|&t| now.saturating_duration_since(t) < window);
        !attempts.is_empty()
    });
    if map.len() >= max_keys
        && let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, attempts)| attempts.last().copied().unwrap_or(now))
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest_key);
    }
}

impl SignInLinkRateLimiter {
    pub fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(SignInLinkRateLimiterState::default()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SignInLinkRateLimiterState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Checks and records the per-IP rate limit (10 per 15 minutes) without
    /// charging the global or per-address outbound buckets.
    pub fn check_and_record_ip(&self, client_ip: &str) -> bool {
        let now = Instant::now();
        let fifteen_mins = Duration::from_secs(15 * 60);
        let mut guard = self.lock_state();

        if let Some(ip_attempts) = guard.per_ip.get_mut(client_ip) {
            ip_attempts.retain(|&t| now.saturating_duration_since(t) < fifteen_mins);
            if ip_attempts.len() >= 10 {
                return false;
            }
            ip_attempts.push(now);
            return true;
        }

        evict_bucket_map_if_full(
            &mut guard.per_ip,
            now,
            fifteen_mins,
            SIGN_IN_MAX_TRACKED_IPS,
        );
        guard.per_ip.insert(client_ip.to_string(), vec![now]);
        true
    }

    /// Checks and records per-address (3/15m, 10/day) and global (100/hr)
    /// outbound email quotas. Must only be called for eligible addresses so
    /// random unauthenticated inputs cannot exhaust the global sign-in quota.
    pub fn check_and_record_outbound(&self, email: &str) -> bool {
        let normalized_email = email.trim().to_ascii_lowercase();
        if normalized_email.is_empty() || normalized_email.len() > SIGN_IN_MAX_EMAIL_LEN {
            return false;
        }

        let now = Instant::now();
        let fifteen_mins = Duration::from_secs(15 * 60);
        let one_hour = Duration::from_secs(60 * 60);
        let one_day = Duration::from_secs(24 * 60 * 60);
        let mut guard = self.lock_state();

        if let Some(addr_attempts) = guard.per_address.get_mut(&normalized_email) {
            addr_attempts.retain(|&t| now.saturating_duration_since(t) < one_day);
            let in_15m = addr_attempts
                .iter()
                .filter(|&&t| now.saturating_duration_since(t) < fifteen_mins)
                .count();
            if in_15m >= 3 || addr_attempts.len() >= 10 {
                return false;
            }
        }

        guard
            .global
            .retain(|&t| now.saturating_duration_since(t) < one_hour);
        if guard.global.len() >= 100 {
            return false;
        }

        if let Some(addr_attempts) = guard.per_address.get_mut(&normalized_email) {
            addr_attempts.push(now);
        } else {
            evict_bucket_map_if_full(
                &mut guard.per_address,
                now,
                one_day,
                SIGN_IN_MAX_TRACKED_ADDRESSES,
            );
            guard.per_address.insert(normalized_email, vec![now]);
        }
        guard.global.push(now);
        true
    }

    /// Checks if a request is allowed by all rate-limit buckets.
    /// If allowed, records the attempt in all buckets and returns true.
    /// If any limit is exceeded, returns false without allocating or recording.
    pub fn check_and_record(&self, email: &str, client_ip: &str) -> bool {
        let now = Instant::now();
        let fifteen_mins = Duration::from_secs(15 * 60);
        let one_hour = Duration::from_secs(60 * 60);
        let one_day = Duration::from_secs(24 * 60 * 60);

        let normalized_email = email.trim().to_ascii_lowercase();
        if normalized_email.len() > SIGN_IN_MAX_EMAIL_LEN {
            return false;
        }

        let mut guard = self.lock_state();

        // 1. Per client IP: 10 per 15 minutes (no insertion on rejection)
        if let Some(ip_attempts) = guard.per_ip.get_mut(client_ip) {
            ip_attempts.retain(|&t| now.saturating_duration_since(t) < fifteen_mins);
            if ip_attempts.len() >= 10 {
                return false;
            }
        }

        // 2. Per address: 3 per 15 minutes, 10 per day
        if !normalized_email.is_empty()
            && let Some(addr_attempts) = guard.per_address.get_mut(&normalized_email)
        {
            addr_attempts.retain(|&t| now.saturating_duration_since(t) < one_day);
            let in_15m = addr_attempts
                .iter()
                .filter(|&&t| now.saturating_duration_since(t) < fifteen_mins)
                .count();
            if in_15m >= 3 || addr_attempts.len() >= 10 {
                return false;
            }
        }

        // 3. Global: 100 per hour
        guard
            .global
            .retain(|&t| now.saturating_duration_since(t) < one_hour);
        if guard.global.len() >= 100 {
            return false;
        }

        // Passed all limits; record the attempt with bounded map eviction
        if let Some(ip_attempts) = guard.per_ip.get_mut(client_ip) {
            ip_attempts.push(now);
        } else {
            evict_bucket_map_if_full(
                &mut guard.per_ip,
                now,
                fifteen_mins,
                SIGN_IN_MAX_TRACKED_IPS,
            );
            guard.per_ip.insert(client_ip.to_string(), vec![now]);
        }
        if !normalized_email.is_empty() {
            if let Some(addr_attempts) = guard.per_address.get_mut(&normalized_email) {
                addr_attempts.push(now);
            } else {
                evict_bucket_map_if_full(
                    &mut guard.per_address,
                    now,
                    one_day,
                    SIGN_IN_MAX_TRACKED_ADDRESSES,
                );
                guard.per_address.insert(normalized_email, vec![now]);
            }
        }
        guard.global.push(now);

        true
    }
}

const STATS_PER_IP_BURST: f64 = 30.0;
const STATS_PER_IP_REFILL_PER_SEC: f64 = 2.0;
const STATS_GLOBAL_BURST: f64 = 120.0;
const STATS_GLOBAL_REFILL_PER_SEC: f64 = 20.0;
const STATS_MAX_TRACKED_IPS: usize = 4_096;
const STATS_IDLE_EVICT_SECS: u64 = 300;
const STATS_MAX_INFLIGHT: usize = 8;
const STATS_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const STATS_MAX_CACHED_BUCKET_ROWS: usize = 10_000;

struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            last_refill: now,
        }
    }

    fn refill(&mut self, now: Instant, burst: f64, refill_per_sec: f64) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * refill_per_sec).min(burst);
        self.last_refill = now;
    }
}

struct StatsRateLimiterState {
    per_ip: std::collections::HashMap<String, TokenBucket>,
    global: TokenBucket,
}

/// Bounds request rate, concurrency, and execution time across all stats and
/// Prometheus HTTP endpoints so loop or distributed floods cannot starve
/// SQLite reads or Tokio worker threads.
pub struct StatsApiGuard {
    rate: std::sync::Mutex<StatsRateLimiterState>,
    inflight: Arc<tokio::sync::Semaphore>,
}

impl StatsApiGuard {
    pub fn new() -> Self {
        Self::with_max_inflight(STATS_MAX_INFLIGHT)
    }

    fn with_max_inflight(max_inflight: usize) -> Self {
        let now = Instant::now();
        Self {
            rate: std::sync::Mutex::new(StatsRateLimiterState {
                per_ip: std::collections::HashMap::new(),
                global: TokenBucket::new(STATS_GLOBAL_BURST, now),
            }),
            inflight: Arc::new(tokio::sync::Semaphore::new(max_inflight.max(1))),
        }
    }

    /// Checks per-IP and global token buckets. Per-IP is checked before
    /// debiting the global bucket so a single flooding client cannot starve
    /// legitimate users on other IPs.
    pub fn check_rate(&self, client_ip: &str) -> bool {
        let now = Instant::now();
        let mut guard = match self.rate.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        if !guard.per_ip.contains_key(client_ip) && guard.per_ip.len() >= STATS_MAX_TRACKED_IPS {
            let idle_cutoff = Duration::from_secs(STATS_IDLE_EVICT_SECS);
            guard
                .per_ip
                .retain(|_, b| now.saturating_duration_since(b.last_refill) < idle_cutoff);
            if guard.per_ip.len() >= STATS_MAX_TRACKED_IPS
                && let Some(oldest_ip) = guard
                    .per_ip
                    .iter()
                    .min_by_key(|(_, b)| b.last_refill)
                    .map(|(k, _)| k.clone())
            {
                guard.per_ip.remove(&oldest_ip);
            }
        }

        let ip_allowed = {
            let ip_bucket = guard
                .per_ip
                .entry(client_ip.to_string())
                .or_insert_with(|| TokenBucket::new(STATS_PER_IP_BURST, now));
            ip_bucket.refill(now, STATS_PER_IP_BURST, STATS_PER_IP_REFILL_PER_SEC);
            ip_bucket.tokens >= 1.0
        };
        if !ip_allowed {
            return false;
        }

        guard
            .global
            .refill(now, STATS_GLOBAL_BURST, STATS_GLOBAL_REFILL_PER_SEC);
        if guard.global.tokens < 1.0 {
            return false;
        }

        if let Some(ip_bucket) = guard.per_ip.get_mut(client_ip) {
            ip_bucket.tokens -= 1.0;
        }
        guard.global.tokens -= 1.0;
        true
    }

    pub fn try_acquire_inflight(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.inflight.clone().try_acquire_owned().ok()
    }
}

impl Default for StatsApiGuard {
    fn default() -> Self {
        Self::new()
    }
}

type RollupBucketsCacheKey = (Vec<String>, String, i64, i64, i64);

pub(crate) struct StatsApiResources {
    pub guard: StatsApiGuard,
    backfill_done_flag: std::sync::atomic::AtomicBool,
    backfill_done_cache: AsyncCache<bool>,
    rollup_buckets_cache: AsyncMapCache<RollupBucketsCacheKey, Vec<crate::db::RollupBucketRow>>,
    label_values_cache: AsyncMapCache<String, Vec<String>>,
    public_subsystems_cache: AsyncCache<Vec<String>>,
}

impl StatsApiResources {
    pub fn new() -> Self {
        Self {
            guard: StatsApiGuard::new(),
            backfill_done_flag: std::sync::atomic::AtomicBool::new(false),
            backfill_done_cache: AsyncCache::new(Duration::from_secs(30)),
            rollup_buckets_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 64),
            label_values_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 64),
            public_subsystems_cache: AsyncCache::new(Duration::from_secs(60)),
        }
    }
}

fn is_trusted_proxy_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Resolves the rate-limit client key safely: remote clients cannot spoof
/// `X-Forwarded-For` to bypass per-IP rate limiting because proxy headers are
/// only consulted when the direct TCP peer is a loopback/private reverse proxy,
/// and walking right-to-left skips internal proxy hops to pick the rightmost
/// non-proxy client address appended by the edge proxy.
fn stats_rate_limit_client_ip(peer: Option<SocketAddr>, headers: &axum::http::HeaderMap) -> String {
    let Some(sock) = peer else {
        return "local".to_string();
    };
    let peer_ip = sock.ip();
    if is_trusted_proxy_ip(peer_ip) {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let mut rightmost_valid = None;
            for part in xff.rsplit(',') {
                if let Ok(ip) = part.trim().parse::<std::net::IpAddr>() {
                    if !is_trusted_proxy_ip(ip) {
                        return ip.to_string();
                    }
                    rightmost_valid.get_or_insert(ip);
                }
            }
            if let Some(ip) = rightmost_valid {
                return ip.to_string();
            }
        }
        if let Some(real) = headers.get("x-real-ip").and_then(|v| v.to_str().ok())
            && let Ok(ip) = real.trim().parse::<std::net::IpAddr>()
        {
            return ip.to_string();
        }
    }
    peer_ip.to_string()
}

fn stats_guard_error_response(
    path: &str,
    status: StatusCode,
    error_type: &'static str,
    message: &'static str,
    retry_after: Option<&'static str>,
) -> axum::response::Response {
    let mut resp = if path.starts_with("/api/v1/") {
        (
            status,
            axum::Json(serde_json::json!({
                "status": "error",
                "errorType": error_type,
                "error": message,
            })),
        )
            .into_response()
    } else {
        (status, message).into_response()
    };
    if let Some(secs) = retry_after {
        resp.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static(secs),
        );
    }
    resp
}

async fn guard_stats_api(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path().to_string();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    let client_ip = stats_rate_limit_client_ip(peer, request.headers());

    if !state.stats_api.guard.check_rate(&client_ip) {
        return stats_guard_error_response(
            &path,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "stats API rate limit exceeded; retry shortly",
            Some("1"),
        );
    }

    let Some(_permit) = state.stats_api.guard.try_acquire_inflight() else {
        return stats_guard_error_response(
            &path,
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded",
            "too many concurrent stats API requests; retry shortly",
            Some("1"),
        );
    };

    match tokio::time::timeout(STATS_REQUEST_TIMEOUT, next.run(request)).await {
        Ok(resp) => resp,
        Err(_) => stats_guard_error_response(
            &path,
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "stats API query timed out",
            None,
        ),
    }
}

/// What the router needs to know about the process it runs in.
///
/// These are facts about this invocation rather than configuration, which is
/// why they arrive separately from Settings. They are grouped because passing
/// them positionally made three consecutive bools that no call site could be
/// read against.
#[derive(Default, Clone)]
pub struct ServerOptions {
    /// Accepts mutations from any address without authentication. Unsafe, and
    /// only set by an explicit command line flag.
    pub allow_all_submit: bool,
    pub smtp_enabled: bool,
    pub dry_run: bool,
    /// The credential this process published for local tooling to present.
    ///
    /// Absent when the token could not be written, in which case local tools
    /// authenticate the same way anyone else does.
    pub local_token: Option<crate::auth::LocalToken>,
    /// Shared UNIX timestamp updated on each iteration of `EmailWorker::run`.
    pub email_worker_heartbeat: Option<Arc<std::sync::atomic::AtomicI64>>,
}

type StateGaugeRows = Vec<(String, std::collections::BTreeMap<String, String>, i64)>;
type RollupSumCacheKey = (Vec<String>, i64, i64, i64, i64, i64);

pub struct AppState {
    pub settings: Arc<crate::settings::Settings>,
    pub db: Arc<Database>,
    pub sender: mpsc::Sender<Event>,
    pub fetch_sender: mpsc::Sender<FetchRequest>,
    pub forge_registry: Arc<crate::forge::ForgeRegistry>,
    pub read_only: bool,
    pub allow_all_submit: bool,
    pub smtp_enabled: bool,
    pub dry_run: bool,
    pub local_token: Option<crate::auth::LocalToken>,
    pub email_worker_heartbeat: Option<Arc<std::sync::atomic::AtomicI64>>,
    pub sign_in_link_rate_limiter: SignInLinkRateLimiter,
    stats_timeline_cache: AsyncMapCache<Option<i64>, serde_json::Value>,
    stats_reviews_cache: AsyncCache<serde_json::Value>,
    stats_tools_cache: AsyncCache<serde_json::Value>,
    messages_count_cache: AsyncCache<usize>,
    patchsets_count_cache: AsyncCache<usize>,
    patchsets_homepage_cache: AsyncCache<Vec<crate::db::PatchsetRow>>,
    messages_homepage_cache: AsyncCache<Vec<crate::db::MessageRow>>,
    bug_subsystems_cache: AsyncMapCache<Option<String>, Vec<serde_json::Value>>,
    pipeline_stats_cache: AsyncCache<crate::db::PipelineMultiWindowStats>,
    stats_state_gauges_cache: AsyncCache<StateGaugeRows>,
    stats_bug_facets_unrestricted_cache: AsyncCache<Vec<crate::db::BugSubsystemFacetSummary>>,
    stats_rollup_sum_cache: AsyncMapCache<RollupSumCacheKey, Vec<crate::db::RollupBucketRow>>,
    project_releases_cache: AsyncCache<Vec<(String, i64)>>,
    pub(crate) stats_api: StatsApiResources,
}

impl AppState {
    pub async fn get_cached_pipeline_stats(
        &self,
        now_ts: i64,
    ) -> anyhow::Result<crate::db::PipelineMultiWindowStats> {
        self.pipeline_stats_cache
            .get_or_fetch(|| async { self.db.get_pipeline_multi_window_stats(now_ts).await })
            .await
    }

    pub async fn get_cached_state_gauges(&self) -> anyhow::Result<StateGaugeRows> {
        self.stats_state_gauges_cache
            .get_or_fetch(|| async { self.db.get_all_state_gauges().await })
            .await
    }

    pub async fn get_cached_unrestricted_bug_facets(
        &self,
    ) -> anyhow::Result<Vec<crate::db::BugSubsystemFacetSummary>> {
        self.stats_bug_facets_unrestricted_cache
            .get_or_fetch(|| async {
                self.db
                    .get_bug_subsystem_facets_o1(None, crate::db::BugVisibility::Unrestricted, 200)
                    .await
            })
            .await
    }

    /// Returns recent major upstream release tags for the configured project
    /// and their UNIX timestamps from the target git repository, cached for
    /// 1 hour.
    pub async fn get_cached_project_releases(&self) -> Vec<(String, i64)> {
        let project = self.settings.project.kind.unwrap_or_default();
        let repo_path = self.settings.git.repository_path.clone();
        self.project_releases_cache
            .get_or_fetch(|| async move {
                Ok::<Vec<(String, i64)>, anyhow::Error>(
                    load_recent_release_tags(project, &repo_path).await,
                )
            })
            .await
            .unwrap_or_default()
    }

    pub async fn get_cached_rollup_sums(
        &self,
        metrics: Vec<String>,
        resolution_secs: i64,
        query_start: i64,
        full_start: i64,
        full_end: i64,
        query_end: i64,
    ) -> anyhow::Result<Vec<crate::db::RollupBucketRow>> {
        let key = (
            metrics.clone(),
            resolution_secs,
            query_start,
            full_start,
            full_end,
            query_end,
        );
        self.stats_rollup_sum_cache
            .get_or_fetch(key, || async move {
                self.db
                    .query_rollup_sums_filtered(
                        &metrics,
                        resolution_secs,
                        query_start,
                        full_start,
                        full_end,
                        query_end,
                        |_, _| true,
                    )
                    .await
            })
            .await
    }

    pub async fn get_cached_stats_backfill_done(&self) -> bool {
        if self
            .stats_api
            .backfill_done_flag
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return true;
        }
        let done = self
            .stats_api
            .backfill_done_cache
            .get_or_fetch(|| async { self.db.is_stats_backfill_done().await })
            .await
            .unwrap_or(false);
        if done {
            self.stats_api
                .backfill_done_flag
                .store(true, std::sync::atomic::Ordering::Release);
        }
        done
    }

    pub async fn get_cached_rollup_buckets<F>(
        &self,
        metrics: Vec<String>,
        filter_key: String,
        resolution_secs: i64,
        min_bucket_ts: i64,
        max_bucket_ts: i64,
        accept_series: F,
    ) -> anyhow::Result<Vec<crate::db::RollupBucketRow>>
    where
        F: Fn(&str, &std::collections::BTreeMap<String, String>) -> bool,
    {
        let key = (
            metrics.clone(),
            filter_key,
            resolution_secs,
            min_bucket_ts,
            max_bucket_ts,
        );
        self.stats_api
            .rollup_buckets_cache
            .get_or_fetch_if(
                key,
                || async move {
                    self.db
                        .query_rollup_buckets_filtered(
                            &metrics,
                            resolution_secs,
                            min_bucket_ts,
                            max_bucket_ts,
                            accept_series,
                        )
                        .await
                },
                |rows| rows.len() <= STATS_MAX_CACHED_BUCKET_ROWS,
            )
            .await
    }

    pub async fn get_cached_series_label_values(&self, name: &str) -> anyhow::Result<Vec<String>> {
        let key = name.to_string();
        let db = self.db.clone();
        self.stats_api
            .label_values_cache
            .get_or_fetch(key.clone(), || async move {
                db.list_series_label_values(&key, 200).await
            })
            .await
    }

    pub async fn get_cached_public_subsystems(&self) -> anyhow::Result<Vec<String>> {
        self.stats_api
            .public_subsystems_cache
            .get_or_fetch(|| async { self.db.list_public_subsystem_names(200).await })
            .await
    }
}

async fn load_recent_release_tags(
    project: crate::project::ProjectId,
    repo_path: &str,
) -> Vec<(String, i64)> {
    let trimmed = repo_path.trim();
    if trimmed.is_empty() || !std::path::Path::new(trimmed).exists() {
        return Vec::new();
    }
    let output = match crate::git_cmd::in_dir_async(trimmed)
        .args([
            "tag",
            "-l",
            "--sort=-creatordate",
            "--format=%(refname:short)\t%(creatordate:unix)",
        ])
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let cutoff = chrono::Utc::now()
        .timestamp()
        .saturating_sub(2 * 365 * 86_400);
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((tag, ts_str)) = line.split_once('\t') else {
            continue;
        };
        let Ok(ts) = ts_str.trim().parse::<i64>() else {
            continue;
        };
        if ts < cutoff {
            break;
        }
        if let Some(label) = release_tag_display_label(project, tag) {
            out.push((label, ts));
            if out.len() >= 24 {
                break;
            }
        }
    }
    out
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_two_part_version(s: &str) -> bool {
    let mut parts = s.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), None) => is_ascii_digits(major) && is_ascii_digits(minor),
        _ => false,
    }
}

fn parse_three_part_version(s: &str) -> Option<(&str, &str, &str)> {
    let mut parts = s.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), Some(patch), None)
            if is_ascii_digits(major) && is_ascii_digits(minor) && is_ascii_digits(patch) =>
        {
            Some((major, minor, patch))
        }
        _ => None,
    }
}

/// Filters git tags down to major upstream release milestones for `project`
/// and returns the short display label used on statistics charts.
///
/// Project-specific filtering keeps stable point releases (for example Linux
/// `v6.12.118` or Sashiko `v.0.9.5`) from crowding out mainline milestones
/// while supporting non-`vX.Y` conventions such as GCC `releases/gcc-X.Y.0`.
fn release_tag_display_label(project: crate::project::ProjectId, tag: &str) -> Option<String> {
    use crate::project::ProjectId;

    match project {
        ProjectId::Linux => {
            let rest = tag.strip_prefix('v')?;
            let core = rest.strip_suffix("-rc1").unwrap_or(rest);
            is_two_part_version(core).then(|| tag.to_string())
        }
        ProjectId::Sashiko => {
            let rest = tag.strip_prefix("v.").or_else(|| tag.strip_prefix('v'))?;
            let (_, _, patch) = parse_three_part_version(rest)?;
            (patch == "0").then(|| tag.to_string())
        }
        ProjectId::Gcc => {
            let rest = tag.strip_prefix("releases/gcc-")?;
            let (major, minor, patch) = parse_three_part_version(rest)?;
            (patch == "0").then(|| format!("gcc-{major}.{minor}.{patch}"))
        }
        ProjectId::Qemu | ProjectId::Zephyr => {
            let rest = tag.strip_prefix('v')?;
            let matches = is_two_part_version(rest)
                || parse_three_part_version(rest).is_some_and(|(_, _, patch)| patch == "0");
            matches.then(|| tag.to_string())
        }
        ProjectId::E2fsprogs => {
            let rest = tag.strip_prefix('v')?;
            let matches = is_two_part_version(rest) || parse_three_part_version(rest).is_some();
            matches.then(|| tag.to_string())
        }
        // llvm-project tags releases as `llvmorg-<major>.<minor>.<patch>`;
        // release candidates carry a `-rcN` suffix and are not releases.
        ProjectId::Llvm => {
            let rest = tag.strip_prefix("llvmorg-")?;
            parse_three_part_version(rest).map(|_| tag.to_string())
        }
        // binutils-gdb uses two independent release trains:
        // `binutils-2_45` / `binutils-2_45_1` and `gdb-16.3-release`.
        ProjectId::BinutilsGdb => {
            if let Some(rest) = tag.strip_prefix("binutils-") {
                let ok = rest
                    .split('_')
                    .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
                return ok.then(|| tag.to_string());
            }
            let rest = tag.strip_prefix("gdb-")?;
            let rest = rest.strip_suffix("-release")?;
            is_two_part_version(rest).then(|| tag.to_string())
        }
    }
}

async fn redirect_www(req: Request, next: Next) -> impl IntoResponse {
    if let Some(host) = req.headers().get("host").and_then(|h| h.to_str().ok()) {
        let host_without_port = host.split(':').next().unwrap_or("");
        if host_without_port == "www.sashiko.dev" {
            let uri = req.uri();
            let new_uri = format!(
                "https://sashiko.dev{}{}",
                uri.path(),
                uri.query().map(|q| format!("?{}", q)).unwrap_or_default()
            );
            return Redirect::permanent(&new_uri).into_response();
        }
    }
    next.run(req).await
}

/// Build the API router with all routes and shared state.
///
/// Extracted from [`run_server`] so that integration tests can construct the
/// router independently (e.g. bind to port 0 for random-port testing).
pub fn build_router(
    settings: Arc<crate::settings::Settings>,
    db: Arc<Database>,
    sender: mpsc::Sender<Event>,
    fetch_sender: mpsc::Sender<FetchRequest>,
    options: ServerOptions,
) -> Router {
    let forge_registry = Arc::new(crate::forge::ForgeRegistry::new());
    let read_only = settings.server.read_only;

    let state = Arc::new(AppState {
        settings: settings.clone(),
        db,
        sender,
        fetch_sender,
        read_only,
        forge_registry,
        allow_all_submit: options.allow_all_submit,
        smtp_enabled: options.smtp_enabled,
        dry_run: options.dry_run,
        local_token: options.local_token,
        email_worker_heartbeat: options.email_worker_heartbeat,
        sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
        stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
        stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
        stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
        messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
        patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
        patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
        messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
        bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
        pipeline_stats_cache: AsyncCache::new(Duration::from_secs(60)),
        stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
        stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(60)),
        stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
        project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
        stats_api: StatsApiResources::new(),
    });

    let stats_routes = Router::new()
        .route("/metrics", get(crate::prom_api::prometheus_metrics))
        .route(
            "/api/v1/query",
            get(crate::prom_api::prom_query)
                .post(crate::prom_api::prom_query)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/query_range",
            get(crate::prom_api::prom_query_range)
                .post(crate::prom_api::prom_query_range)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/query_batch",
            post(crate::prom_api::prom_query_batch)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/labels",
            get(crate::prom_api::prom_labels)
                .post(crate::prom_api::prom_labels)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/v1/label/{name}/values",
            get(crate::prom_api::prom_label_values),
        )
        .route("/api/v1/metadata", get(crate::prom_api::prom_metadata))
        .route("/api/stats", get(get_stats))
        .route("/api/stats/timeline", get(stats_timeline))
        .route("/api/stats/reviews", get(stats_reviews))
        .route("/api/stats/tools", get(stats_tools))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard_stats_api,
        ));

    Router::new()
        .route("/health", get(health_check))
        .route("/api/health", get(health_check))
        .merge(stats_routes)
        .route("/api/config", get(get_config))
        .route("/api/lists", get(list_mailing_lists))
        .route("/api/patchsets", get(list_patchsets))
        .route("/api/messages", get(list_messages))
        .route("/api/patch", get(get_patchset))
        .route("/api/patchset", get(get_patchset_summary))
        .route("/api/message", get(get_message))
        .route("/api/review", get(get_review))
        .route("/api/review_log", get(get_review_log))
        .route(
            "/api/submit",
            post(submit_patch).layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .route(
            "/api/auth/request-link",
            post(request_link).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/auth/verify",
            get(verify_link)
                .post(verify_link_post)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/api/auth/refresh", post(refresh_token))
        .route(
            "/api/auth/token",
            post(create_auth_token).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/api/patchset/rerun", post(rerun_patchset))
        .route(
            "/api/patchset/release-embargo",
            post(release_patchset_embargo),
        )
        .route("/api/patchset/cancel", post(cancel_patchset))
        .route("/api/patch/rerun", post(rerun_patch))
        .route("/api/bug", get(get_bug))
        .route("/api/bug/markdown", get(get_bug_markdown))
        .route("/api/bugs", get(list_bugs))
        .route("/api/bugs/subsystems", get(list_bug_subsystems))
        .route("/api/subsystems", get(list_bug_subsystems))
        .route("/api/bug/logs", get(get_bug_logs))
        .route("/api/bug/raw", get(get_bug_raw))
        .route("/api/bug/input", get(get_bug_input))
        .route("/api/bug/enrichments", get(get_bug_enrichments))
        .route("/api/bug/analyze", post(analyze_bug))
        .route("/api/bug/action", post(bug_action))
        .route("/bug/{bugid}", get(bug_path_handler))
        .route(
            "/api/webhook/{provider}",
            post(forge_webhook).layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .route("/", get_service(ServeFile::new("static/index.html")))
        .route("/robots.txt", get(robots_txt))
        .route("/auth/verify", get(serve_auth_verify_page))
        .nest_service("/static", ServeDir::new("static"))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_invalid_authorization,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            add_security_headers,
        ))
        .layer(middleware::from_fn(redirect_www))
        .with_state(state)
}

async fn add_security_headers(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(axum::http::header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(axum::http::HeaderValue::from_static("nosniff"));
    headers
        .entry(axum::http::header::X_FRAME_OPTIONS)
        .or_insert(axum::http::HeaderValue::from_static("DENY"));
    headers
        .entry(axum::http::header::REFERRER_POLICY)
        .or_insert(axum::http::HeaderValue::from_static("no-referrer"));
    let csp = if state.settings.server.analytics_id.is_some() {
        "default-src 'self'; script-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net https://www.googletagmanager.com; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' https://www.google-analytics.com https://*.google-analytics.com https://*.analytics.google.com; font-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
    } else {
        "default-src 'self'; script-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
    };
    headers
        .entry(axum::http::header::CONTENT_SECURITY_POLICY)
        .or_insert(axum::http::HeaderValue::from_static(csp));
    response
}

async fn reject_invalid_authorization(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Result<axum::response::Response, (StatusCode, &'static str)> {
    let headers = request.headers();
    let is_metrics_scrape = request.uri().path() == "/metrics"
        && crate::prom_api::presents_metrics_token(headers, &state);
    if headers.contains_key(axum::http::header::AUTHORIZATION)
        && !presents_local_token(headers, &state)
        && !is_metrics_scrape
    {
        crate::auth::authenticate_bearer_header(headers, &state)?;
    }
    Ok(next.run(request).await)
}

pub async fn run_server(
    settings: Arc<crate::settings::Settings>,
    db: Arc<Database>,
    sender: mpsc::Sender<Event>,
    fetch_sender: mpsc::Sender<FetchRequest>,
    options: ServerOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let app = build_router(settings.clone(), db, sender, fetch_sender, options);

    let bind_addr = format!("{}:{}", settings.server.host, settings.server.port);
    let addrs: Vec<SocketAddr> = bind_addr
        .to_socket_addrs()
        .map_err(|e| anyhow::anyhow!("invalid bind address '{}': {}", bind_addr, e))?
        .collect();
    info!("Web API listening on {:?}", addrs);

    let listener = TcpListener::bind(addrs.as_slice()).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;

    Ok(())
}

const ROBOTS_TXT: &str = include_str!("../static/robots.txt");

async fn robots_txt() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        ROBOTS_TXT,
    )
}

fn normalize_thread_message_id(message_id: &str) -> String {
    message_id.trim_matches(['<', '>']).to_string()
}

fn generate_synthetic_id(prefix: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let start = SystemTime::now();
    let since_the_epoch = start
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards");
    // e.g. sashiko-local-1715890000-12345
    format!(
        "sashiko-{}-{}-{}@sashiko.local",
        prefix,
        since_the_epoch.as_secs(),
        fastrand::u32(..)
    )
}

async fn submit_patch(
    auth: crate::auth::OptionalAuthUser,
    // Logged on a refusal to give an operator something to grep for. It is
    // deliberately not passed to is_authorized: where a request comes from
    // decides nothing.
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    // Extracted as Json only once the caller is authorized: as an argument,
    // axum would buffer and parse the body for anyone who asks.
    request: axum::extract::Request,
) -> Result<Json<SubmitResponse>, axum::response::Response> {
    if state.read_only {
        return Err(StatusCode::FORBIDDEN.into_response());
    }

    if !is_authorized(
        &state,
        &headers,
        auth.0.as_ref(),
        crate::settings::Permission::Ingest,
    ) {
        warn!("Refused unauthorized patch submission from {}", addr);
        return Err(StatusCode::FORBIDDEN.into_response());
    }

    let verified_caller =
        match extract_verified_caller(&state.settings.server, &headers, auth.0.as_ref()) {
            Ok(caller) => caller,
            Err(reason) => {
                warn!(
                    "Refused submission with invalid caller identity header from {}: {}",
                    addr, reason
                );
                return Err(StatusCode::BAD_REQUEST.into_response());
            }
        };
    if verified_caller
        .as_ref()
        .is_some_and(|c| c.is_blocklisted(&state.settings.server.acl))
    {
        warn!("Refused blocklisted caller on /api/submit from {}", addr);
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let submitter_email = verified_caller.map(|c| c.canonical);

    use axum::extract::FromRequest;
    let Json(payload) = Json::<SubmitRequest>::from_request(request, &state)
        .await
        .map_err(IntoResponse::into_response)?;

    match payload {
        SubmitRequest::Inject {
            raw,
            base_commit,
            skip_subjects,
            only_subjects,
        } => {
            // A baseline that names no commit would be resolved as a ref,
            // or reach git and the review log verbatim.
            if raw.trim().is_empty()
                || base_commit
                    .as_deref()
                    .is_some_and(|b| CommitId::parse(b).is_none())
            {
                return Err(StatusCode::BAD_REQUEST.into_response());
            }
            // Basic guardrail
            if !raw.contains("From ") && !raw.contains("Subject:") {
                return Err(StatusCode::BAD_REQUEST.into_response());
            }

            let id = generate_synthetic_id("inject");
            info!("Received raw mbox injection: {} (len: {})", id, raw.len());

            let submitted_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .ok();

            let event = Event::RawMboxSubmitted {
                raw,
                submission_id: id.clone(),
                source: MessageSource::ApiInject,
                group: "api-submit".to_string(),
                baseline: base_commit,
                skip_subjects,
                only_subjects,
                submitted_at,
                submitter_email,
            };

            if let Err(e) = state.sender.send(event).await {
                error!("Failed to send raw mbox to queue: {}", e);
                return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }

            Ok(Json(SubmitResponse {
                status: "accepted".to_string(),
                id,
            }))
        }
        SubmitRequest::Remote {
            sha,
            repo,
            skip_subjects,
            only_subjects,
        }
        | SubmitRequest::RemoteRange {
            sha,
            repo,
            skip_subjects,
            only_subjects,
        } => {
            let has_invalid_ref = sha.trim_matches('.').is_empty()
                || sha.chars().any(char::is_whitespace)
                || sha.split("..").count() > 2
                || sha.split("..").any(|part| {
                    let part = part.trim_start_matches('.');
                    part.starts_with('-') || part.starts_with('+') || part.contains(':')
                });
            if has_invalid_ref {
                return Err(StatusCode::BAD_REQUEST.into_response());
            }
            let id = sha.clone();
            let repo_display = repo
                .as_deref()
                .map(crate::utils::redact_secret)
                .unwrap_or_else(|| "local".to_string());
            info!(
                "Received remote fetch request: {} from {}",
                sha, repo_display
            );

            // Optimistic check: If we already have this patchset in the DB,
            // skip creating placeholder and skip fetch queue entirely.
            match state.db.has_patchset_by_msgid(&id).await {
                Ok(true) => {
                    debug!(
                        "Remote fetch request for already ingested SHA {}, skipping placeholder and fetch",
                        id
                    );
                    return Ok(Json(SubmitResponse {
                        status: "accepted".to_string(),
                        id,
                    }));
                }
                Err(e) => {
                    error!("Failed to check if patchset exists: {}", e);
                }
                _ => {}
            }

            let repo_path = std::path::Path::new(&state.settings.git.repository_path);
            let already_local =
                repo_path.exists() && crate::git_ops::git_range_exists(repo_path, &sha).await;

            if !already_local && repo.is_none() {
                warn!(
                    "Refused remote fetch request for {}: commit not found in local repository and no remote URL provided",
                    sha
                );
                return Err(StatusCode::BAD_REQUEST.into_response());
            }

            let effective_repo = if already_local {
                if repo.is_some() {
                    debug!(
                        "Target {} is already present in local git repository, skipping remote fetch for {}",
                        sha, repo_display
                    );
                }
                None
            } else {
                repo.clone()
            };

            if let Some(ref repo_url) = effective_repo
                && !crate::forge::is_safe_submit_repo_url(repo_url)
            {
                warn!(
                    "Refused remote fetch request for {}: rejected unsafe repository URL {}",
                    sha,
                    crate::utils::redact_secret(repo_url)
                );
                return Err(StatusCode::BAD_REQUEST.into_response());
            }

            let repo_display = if already_local {
                "local".to_string()
            } else {
                repo_display
            };

            let placeholder_id = format!("{}@sashiko.local", id);
            // Create a placeholder record in the DB so the user can track status
            let ps_id = match state
                .db
                .create_fetching_patchset_with_submitter(
                    &placeholder_id,
                    &format!("Fetching {} from {}...", sha, repo_display),
                    skip_subjects.as_ref(),
                    only_subjects.as_ref(),
                    None,
                    None,
                    None,
                    None,
                    submitter_email.as_deref(),
                )
                .await
            {
                Ok(ps_id) => ps_id,
                Err(e) => {
                    error!("Failed to create placeholder patchset: {}", e);
                    return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
            };

            let should_enqueue = match state.db.get_patchset_status(ps_id).await {
                Ok(Some(status)) => status == "Fetching",
                Ok(None) => false,
                Err(e) => {
                    error!("Failed to inspect placeholder patchset status: {}", e);
                    fail_fetching_patchset_logged(
                        &state.db,
                        &placeholder_id,
                        "Failed to verify placeholder patchset status",
                    )
                    .await;
                    return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
            };

            if should_enqueue {
                let req = FetchRequest {
                    repo_url: effective_repo.clone(),
                    commit_hash: sha.clone(),
                    mr_url: None,
                    mr_title: None,
                    mr_number: None,
                };

                if crate::fetcher::url_has_embedded_credentials(effective_repo.as_deref()) {
                    if let Err(e) = state.fetch_sender.try_send(req) {
                        error!("Failed to send fetch request to queue: {}", e);
                        fail_fetching_patchset_logged(
                            &state.db,
                            &placeholder_id,
                            "Failed to queue in-memory fetch request",
                        )
                        .await;
                        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
                    }
                } else {
                    if let Err(e) = state
                        .db
                        .enqueue_fetch_request(effective_repo.as_deref(), &sha, None, None, None)
                        .await
                    {
                        error!("Failed to persist fetch request in fetch_queue: {}", e);
                        fail_fetching_patchset_logged(
                            &state.db,
                            &placeholder_id,
                            "Failed to enqueue fetch request",
                        )
                        .await;
                        return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    }
                    let _ = state.fetch_sender.try_send(req);
                }
            }

            Ok(Json(SubmitResponse {
                status: "accepted".to_string(),
                id,
            }))
        }
        SubmitRequest::Thread { msgid } => {
            let id = generate_synthetic_id("thread");
            // Keep the canonical message ID in application state. The Lore
            // client encodes it exactly once when constructing the URL.
            let clean_msgid = normalize_thread_message_id(&msgid);
            info!(
                "Received thread fetch request: {} (msgid: {})",
                id, clean_msgid
            );

            // Create a placeholder record in the DB so the user can track status
            if let Err(e) = state
                .db
                .create_fetching_patchset_with_submitter(
                    &clean_msgid,
                    &format!("Fetching thread {}...", clean_msgid),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    submitter_email.as_deref(),
                )
                .await
            {
                tracing::error!("Failed to create placeholder patchset: {}", e);
                // Non-fatal, just continue
            }

            let msgid_clone = clean_msgid.clone();
            let sender = state.sender.clone();

            tokio::spawn(async move {
                if let Err(e) =
                    fetch_and_inject_thread(&msgid_clone, sender.clone(), submitter_email).await
                {
                    tracing::error!("Failed to fetch thread {}: {}", msgid_clone, e);
                    let _ = sender
                        .send(Event::IngestionFailed {
                            article_id: msgid_clone.clone(),
                            error: format!("Failed to fetch thread: {}", e),
                            source: MessageSource::ApiFetchThread,
                        })
                        .await;
                }
            });

            Ok(Json(SubmitResponse {
                status: "accepted".to_string(),
                id, // The client might expect this ID
            }))
        }
    }
}

async fn fail_fetching_patchset_logged(db: &Database, root_msg_id: &str, err_msg: &str) {
    if let Err(e) = db.fail_fetching_patchset(root_msg_id, err_msg).await {
        error!(
            "Failed to mark fetching patchset {} as Failed: {}",
            root_msg_id, e
        );
    }
}

async fn fetch_and_inject_thread(
    msgid: &str,
    sender: tokio::sync::mpsc::Sender<Event>,
    submitter_email: Option<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let raw = LoreMboxClient::new()?.fetch_thread(msgid).await?;
    let raw = tokio::task::spawn_blocking(move || String::from_utf8(raw)).await??;

    let submitted_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .ok();

    let event = Event::RawMboxSubmitted {
        raw,
        submission_id: msgid.to_string(),
        source: MessageSource::ApiFetchThread,
        group: "api-submit".to_string(),
        baseline: None,
        skip_subjects: None,
        only_subjects: None,
        submitted_at,
        submitter_email,
    };

    sender.send(event).await?;
    Ok(())
}

async fn list_mailing_lists(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<serde_json::Value>>, StatusCode> {
    let lists = state.db.get_mailing_lists().await.map_err(|e| {
        error!("Failed to get mailing lists: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let result = lists
        .into_iter()
        .map(|(name, group)| {
            serde_json::json!({
                "name": name,
                "group": group
            })
        })
        .collect();

    Ok(Json(result))
}

const MAX_UNAUTHENTICATED_LIST_PAGE: usize = 20;

fn is_authenticated_reader(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
) -> bool {
    if is_auth_blocklisted(state, auth) {
        return false;
    }
    state.settings.server.testing_mode || auth.is_some() || presents_local_token(headers, state)
}

async fn list_patchsets(
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): OptionalPrincipal,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(pagination): Query<Pagination>,
) -> Result<Json<PatchsetsResponse>, StatusCode> {
    let page = pagination.page.unwrap_or(1).max(1);
    if page > MAX_UNAUTHENTICATED_LIST_PAGE
        && !is_authenticated_reader(&state, &headers, auth.0.as_ref())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let per_page = pagination.per_page.unwrap_or(50).clamp(1, 100);
    let offset = (page - 1) * per_page;

    let mut items = if pagination.q.is_none()
        && pagination.mailing_list.is_none()
        && page == 1
        && per_page == 50
    {
        state
            .patchsets_homepage_cache
            .get_or_fetch(|| async {
                state
                    .db
                    .get_patchsets(per_page, offset, None, None)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            })
            .await?
    } else {
        state
            .db
            .get_patchsets(
                per_page,
                offset,
                pagination.q.clone(),
                pagination.mailing_list.clone(),
            )
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };
    populate_embargoed_patchset_findings(&state, &headers, auth.0.as_ref(), &principal, &mut items)
        .await?;

    let total = if pagination.q.is_none() && pagination.mailing_list.is_none() {
        state
            .patchsets_count_cache
            .get_or_fetch(|| async {
                state
                    .db
                    .count_patchsets(None, None)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            })
            .await?
    } else {
        state
            .db
            .count_patchsets(pagination.q.clone(), pagination.mailing_list.clone())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };

    Ok(Json(PatchsetsResponse {
        items,
        total,
        page,
        per_page,
    }))
}

async fn list_messages(
    auth: crate::auth::OptionalAuthUser,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(pagination): Query<Pagination>,
) -> Result<Json<MessagesResponse>, StatusCode> {
    let page = pagination.page.unwrap_or(1).max(1);
    if page > MAX_UNAUTHENTICATED_LIST_PAGE
        && !is_authenticated_reader(&state, &headers, auth.0.as_ref())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let per_page = pagination.per_page.unwrap_or(50).clamp(1, 100);
    let offset = (page - 1) * per_page;

    let items = if pagination.q.is_none()
        && pagination.mailing_list.is_none()
        && page == 1
        && per_page == 50
    {
        state
            .messages_homepage_cache
            .get_or_fetch(|| async {
                state
                    .db
                    .get_messages(per_page, offset, None, None)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            })
            .await?
    } else {
        state
            .db
            .get_messages(
                per_page,
                offset,
                pagination.q.clone(),
                pagination.mailing_list.clone(),
            )
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };
    let total = if pagination.q.is_none() && pagination.mailing_list.is_none() {
        state
            .messages_count_cache
            .get_or_fetch(|| async {
                state
                    .db
                    .count_messages(None, None)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            })
            .await?
    } else {
        state
            .db
            .count_messages(pagination.q.clone(), pagination.mailing_list.clone())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };

    Ok(Json(MessagesResponse {
        items,
        total,
        page,
        per_page,
    }))
}

fn is_auth_blocklisted(state: &AppState, auth: Option<&crate::auth::AuthUser>) -> bool {
    if let Some(user) = auth {
        if state.settings.server.acl.is_blocklisted(&user.email) {
            return true;
        }
        if user
            .sid
            .as_deref()
            .is_some_and(|sid| state.settings.server.acl.is_blocklisted(sid))
        {
            return true;
        }
    }
    false
}

/// Resolves `(can_view_embargoed, can_release_embargo)` for an embargoed
/// patchset in a single pass.
///
/// Viewing embargoed results is a read operation: it is permitted in
/// `read_only` mode and for read-scoped API tokens (`BugAccess::Read`), whereas
/// releasing an embargo mutates state and requires `!state.read_only` and
/// `BugAccess::Manage` (or `Permission::Review`).
async fn resolve_patchset_embargo_access(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
    principal: &Principal,
    patchset_id: i64,
) -> Result<(bool, bool), StatusCode> {
    if is_auth_blocklisted(state, auth) {
        return Ok((false, false));
    }
    if is_authorized(state, headers, auth, crate::settings::Permission::Review) {
        return Ok((true, !state.read_only));
    }
    if !principal.has_any_embargo_visibility() {
        return Ok((false, false));
    }
    if principal.has_global_embargo_visibility() {
        let can_release = !state.read_only && principal.may_release_embargo(&[]);
        return Ok((true, can_release));
    }
    let sections = state
        .db
        .authorizing_sections_for_patchset(patchset_id)
        .await
        .map_err(|e| {
            tracing::error!("Database error resolving patchset authority: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let titles: Vec<SectionTitle> = sections.iter().map(|s| SectionTitle::new(s)).collect();
    let can_view = principal.may_view_embargoed(&titles);
    let can_release = !state.read_only && principal.may_release_embargo(&titles);
    Ok((can_view, can_release))
}

async fn can_release_patchset_embargo(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
    principal: &Principal,
    patchset_id: i64,
) -> Result<bool, StatusCode> {
    let (_, can_release) =
        resolve_patchset_embargo_access(state, headers, auth, principal, patchset_id).await?;
    Ok(can_release)
}

/// Populates `findings_low/medium/high/critical` on embargoed rows in `items`
/// when the caller is authorized to view embargoed results for those patchsets.
async fn populate_embargoed_patchset_findings(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
    principal: &Principal,
    items: &mut [crate::db::PatchsetRow],
) -> Result<(), StatusCode> {
    if is_auth_blocklisted(state, auth) {
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp();
    let embargoed_ids: Vec<i64> = items
        .iter()
        .filter(|row| {
            row.status.as_deref() == Some("Embargoed")
                || row.embargo_until.is_some_and(|until| until > now)
        })
        .map(|row| row.id)
        .collect();
    if embargoed_ids.is_empty() {
        return Ok(());
    }

    let visible_ids: std::collections::HashSet<i64> =
        if is_authorized(state, headers, auth, crate::settings::Permission::Review)
            || principal.has_global_embargo_visibility()
        {
            embargoed_ids.iter().copied().collect()
        } else if !principal.has_any_embargo_visibility() {
            return Ok(());
        } else {
            let sections = state
                .db
                .authorizing_sections_for_patchsets(&embargoed_ids)
                .await
                .map_err(|e| {
                    tracing::error!("Database error resolving patchsets authority: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
            embargoed_ids
                .iter()
                .copied()
                .filter(|id| {
                    let titles: Vec<SectionTitle> = sections
                        .get(id)
                        .map(|names| names.iter().map(|s| SectionTitle::new(s)).collect())
                        .unwrap_or_default();
                    principal.may_view_embargoed(&titles)
                })
                .collect()
        };

    if visible_ids.is_empty() {
        return Ok(());
    }

    let visible_vec: Vec<i64> = visible_ids.iter().copied().collect();
    let counts = state
        .db
        .get_patchset_finding_counts(&visible_vec)
        .await
        .map_err(|e| {
            tracing::error!("Database error fetching embargoed finding counts: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    for row in items.iter_mut() {
        if visible_ids.contains(&row.id) {
            let (low, medium, high, critical) =
                counts.get(&row.id).copied().unwrap_or((0, 0, 0, 0));
            row.findings_low = Some(low);
            row.findings_medium = Some(medium);
            row.findings_high = Some(high);
            row.findings_critical = Some(critical);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn attach_patchset_flags(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
    principal: &Principal,
    details: &mut serde_json::Value,
    page: Option<u32>,
    per_page: Option<u32>,
    include_logs: bool,
) -> Result<(), StatusCode> {
    let now = chrono::Utc::now().timestamp();
    let is_embargoed = details
        .get("embargo_until")
        .and_then(|v| v.as_i64())
        .is_some_and(|until| until > now);
    let (can_view, can_release) = if is_embargoed
        && let Some(ps_id) = details.get("id").and_then(|v| v.as_i64())
    {
        let (view, release) =
            resolve_patchset_embargo_access(state, headers, auth, principal, ps_id).await?;
        if view {
            let reviews = state
                .db
                .get_embargoed_patchset_reviews(ps_id, page, per_page, include_logs)
                .await
                .map_err(|e| {
                    tracing::error!("Database error fetching embargoed patchset reviews: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
            if let Some(obj) = details.as_object_mut() {
                obj.insert("reviews".to_string(), serde_json::Value::Array(reviews));
            }
        }
        (view, release)
    } else {
        (false, false)
    };
    if let Some(obj) = details.as_object_mut() {
        obj.insert(
            "smtp_enabled".to_string(),
            serde_json::Value::Bool(state.smtp_enabled),
        );
        obj.insert(
            "dry_run".to_string(),
            serde_json::Value::Bool(state.dry_run),
        );
        obj.insert(
            "can_view_embargoed".to_string(),
            serde_json::Value::Bool(can_view),
        );
        obj.insert(
            "can_release_embargo".to_string(),
            serde_json::Value::Bool(can_release),
        );
    }
    Ok(())
}

async fn get_patchset(
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): OptionalPrincipal,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<PatchQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let result = if let Ok(id_val) = query.id.parse::<i64>() {
        if !is_authenticated_reader(&state, &headers, auth.0.as_ref()) {
            return Err(StatusCode::FORBIDDEN);
        }
        debug!("Fetching details for patchset id: {}", id_val);
        state
            .db
            .get_patchset_details(id_val, query.page, query.page_size())
            .await
    } else if query.id.contains('-') && !query.id.contains('@') {
        debug!("Fetching details for patchset slug: {}", query.id);
        state
            .db
            .get_patchset_details_by_slug(&query.id, query.page, query.page_size())
            .await
    } else {
        debug!("Fetching details for patchset msgid: {}", query.id);
        state
            .db
            .get_patchset_details_by_msgid(&query.id, query.page, query.page_size())
            .await
    };

    match result {
        Ok(Some(mut details)) => {
            attach_patchset_flags(
                &state,
                &headers,
                auth.0.as_ref(),
                &principal,
                &mut details,
                query.page,
                query.page_size(),
                true,
            )
            .await?;
            redact_embedded_bugs(&state, &principal, &mut details).await?;
            Ok(Json(details))
        }
        Ok(None) => {
            debug!("Patchset not found: {}", query.id);
            Err(StatusCode::NOT_FOUND)
        }
        Err(e) => {
            error!("Database error: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn enforce_review_embargo(
    state: &Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
    principal: &Principal,
    details: &serde_json::Value,
) -> Result<(), StatusCode> {
    let now = chrono::Utc::now().timestamp();
    if let Some(until) = details.get("embargo_until").and_then(|v| v.as_i64())
        && until > now
    {
        let Some(ps_id) = details.get("patchset_id").and_then(|v| v.as_i64()) else {
            return Err(StatusCode::NOT_FOUND);
        };
        let (can_view, _) =
            resolve_patchset_embargo_access(state, headers, auth, principal, ps_id).await?;
        if !can_view {
            return Err(StatusCode::NOT_FOUND);
        }
    }
    Ok(())
}

async fn get_review(
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): OptionalPrincipal,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<ReviewQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let result = if let Some(ps_id) = query.patchset_id {
        if !is_authenticated_reader(&state, &headers, auth.0.as_ref()) {
            return Err(StatusCode::FORBIDDEN);
        }
        debug!("Fetching latest review for patchset id: {}", ps_id);
        state.db.get_latest_review_for_patchset(ps_id).await
    } else if let Some(id) = query.id {
        debug!("Fetching details for review id: {}", id);
        state.db.get_review_details(id).await
    } else {
        return Err(StatusCode::BAD_REQUEST);
    };

    match result {
        Ok(Some(mut details)) => {
            enforce_review_embargo(&state, &headers, auth.0.as_ref(), &principal, &details).await?;
            redact_embedded_bugs(&state, &principal, &mut details).await?;
            Ok(Json(details))
        }
        Ok(None) => {
            debug!("Review not found");
            Err(StatusCode::NOT_FOUND)
        }
        Err(e) => {
            error!("Database error: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn get_patchset_summary(
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): OptionalPrincipal,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<PatchQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let result = if let Ok(id_val) = query.id.parse::<i64>() {
        if !is_authenticated_reader(&state, &headers, auth.0.as_ref()) {
            return Err(StatusCode::FORBIDDEN);
        }
        debug!("Fetching summary for patchset id: {}", id_val);
        state
            .db
            .get_patchset_summary(id_val, query.page, query.page_size())
            .await
    } else if query.id.contains('-') && !query.id.contains('@') {
        debug!("Fetching summary for patchset slug: {}", query.id);
        state
            .db
            .get_patchset_summary_by_slug(&query.id, query.page, query.page_size())
            .await
    } else {
        debug!("Fetching summary for patchset msgid: {}", query.id);
        state
            .db
            .get_patchset_summary_by_msgid(&query.id, query.page, query.page_size())
            .await
    };

    match result {
        Ok(Some(mut details)) => {
            attach_patchset_flags(
                &state,
                &headers,
                auth.0.as_ref(),
                &principal,
                &mut details,
                query.page,
                query.page_size(),
                false,
            )
            .await?;
            redact_embedded_bugs(&state, &principal, &mut details).await?;
            Ok(Json(details))
        }
        Ok(None) => {
            debug!("Patchset not found: {}", query.id);
            Err(StatusCode::NOT_FOUND)
        }
        Err(e) => {
            error!("Database error: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn get_review_log(
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): OptionalPrincipal,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<ReviewQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let result = if let Some(ps_id) = query.patchset_id {
        if !is_authenticated_reader(&state, &headers, auth.0.as_ref()) {
            return Err(StatusCode::FORBIDDEN);
        }
        debug!("Fetching latest review log for patchset id: {}", ps_id);
        state.db.get_latest_review_for_patchset(ps_id).await
    } else if let Some(id) = query.id {
        debug!("Fetching details for review id: {}", id);
        state.db.get_review_details(id).await
    } else {
        return Err(StatusCode::BAD_REQUEST);
    };

    match result {
        Ok(Some(mut details)) => {
            enforce_review_embargo(&state, &headers, auth.0.as_ref(), &principal, &details).await?;
            redact_embedded_bugs(&state, &principal, &mut details).await?;
            Ok(Json(details))
        }
        Ok(None) => {
            debug!("Review not found");
            Err(StatusCode::NOT_FOUND)
        }
        Err(e) => {
            error!("Database error: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Resolves what the caller may do to one bug, from the MAINTAINERS sections
/// attributed to it and its optional `assignee`. Subsystem names derived from
/// a path prefix or supplied by the reporter name nobody and are excluded by
/// the accessor.
async fn bug_access(
    state: &AppState,
    principal: &Principal,
    bug_id: i64,
    assignee: Option<&str>,
) -> Result<BugAccess, StatusCode> {
    bug_access_for_query(state, principal, bug_id, assignee, false).await
}

/// Resolves what the caller may do to one bug, accounting for its optional
/// `assignee` and whether the request addressed the bug by its `bugid` / `slug`.
async fn bug_access_for_query(
    state: &AppState,
    principal: &Principal,
    bug_id: i64,
    assignee: Option<&str>,
    by_bugid: bool,
) -> Result<BugAccess, StatusCode> {
    let sections = state
        .db
        .authorizing_sections_for_bug(bug_id)
        .await
        .map_err(|e| {
            tracing::error!("Database error resolving bug authority: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let titles: Vec<SectionTitle> = sections.iter().map(|s| SectionTitle::new(s)).collect();
    Ok(principal.access_to_bug(&titles, assignee, by_bugid))
}

/// Resolves the caller's standing for a single-bug read route.
///
/// Addressing a bug by its `bugid` / `slug` is a capability read, so an
/// unauthenticated caller (no `Authorization` header, or the local operator
/// token) resolves to the anonymous principal rather than being rejected with
/// 401; invalid, expired, or revoked `Authorization` tokens are rejected before
/// reaching here. Addressing a bug by its sequential numeric `id` requires an
/// authenticated principal.
fn resolve_bug_read_principal(
    principal: Principal,
    query: &BugQuery,
) -> Result<Principal, StatusCode> {
    if principal.is_authenticated() || query.by_bugid() {
        Ok(principal)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// The subset of the given bugs the caller may read, resolved in two batch
/// queries (authorizing sections and assignees).
async fn readable_bug_ids(
    state: &AppState,
    principal: &Principal,
    bug_ids: &[i64],
) -> Result<std::collections::HashSet<i64>, StatusCode> {
    let sections = state
        .db
        .authorizing_sections_for_bugs(bug_ids)
        .await
        .map_err(|e| {
            tracing::error!("Database error resolving bug authority: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let assignees = state.db.assignees_for_bugs(bug_ids).await.map_err(|e| {
        tracing::error!("Database error resolving bug assignees: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(bug_ids
        .iter()
        .copied()
        .filter(|id| {
            let titles: Vec<SectionTitle> = sections
                .get(id)
                .map(|names| names.iter().map(|s| SectionTitle::new(s)).collect())
                .unwrap_or_default();
            let assignee = assignees.get(id).map(String::as_str);
            principal.access_to_bug(&titles, assignee, false).can_read()
        })
        .collect())
}

async fn lookup_bug(state: &AppState, query: &BugQuery) -> Result<crate::db::Bug, StatusCode> {
    if let Some(id) = query.id {
        state.db.get_bug(id).await
    } else if let Some(bugid) = query.effective_bugid() {
        state.db.get_bug_by_bugid(bugid).await
    } else {
        return Err(StatusCode::BAD_REQUEST);
    }
    .map_err(|e| {
        tracing::error!("Database error fetching bug: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?
    .ok_or(StatusCode::NOT_FOUND)
}

/// Loads the bug the query names and confirms the caller holds subsystem or
/// global authority to read it.
///
/// A bug outside the caller's authority answers 404, byte for byte the same as
/// a bug that does not exist, so the response does not disclose which of the
/// two it was.
async fn readable_bug(
    state: &AppState,
    principal: &Principal,
    query: &BugQuery,
) -> Result<crate::db::Bug, StatusCode> {
    let bug = lookup_bug(state, query).await?;
    if !bug_access(state, principal, bug.id, bug.assignee.as_deref())
        .await?
        .can_read()
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(bug)
}

/// Loads the bug for `GET /api/bug`, granting capability read access when the
/// caller addresses the bug by its `bugid` / `slug`.
async fn readable_bug_for_view(
    state: &AppState,
    principal: &Principal,
    query: &BugQuery,
) -> Result<(crate::db::Bug, BugAccess), StatusCode> {
    let bug = lookup_bug(state, query).await?;
    let access = bug_access_for_query(
        state,
        principal,
        bug.id,
        bug.assignee.as_deref(),
        query.by_bugid(),
    )
    .await?;
    if !access.can_read() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((bug, access))
}

/// Returns all bug IDs referenced by the bug's current or historical duplicate
/// relations (both `bug.duplicate_of_id` and any `old`/`new` targets recorded
/// in `duplicate_of_id` audit enrichments).
fn referenced_duplicate_ids(bug: &crate::db::Bug) -> Vec<i64> {
    let mut ids = Vec::new();
    if let Some(id) = bug.duplicate_of_id {
        ids.push(id);
    }
    for enrichment in &bug.enrichments {
        if enrichment.kind == "audit"
            && let Some(data) = &enrichment.data_json
            && data["field"].as_str() == Some("duplicate_of_id")
        {
            for key in ["old", "new"] {
                if let Some(id) = data[key]
                    .as_i64()
                    .or_else(|| data[key].as_str().and_then(|s| s.parse::<i64>().ok()))
                {
                    ids.push(id);
                }
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Redacts `audit` (`duplicate_of_id`) and `deduplication` enrichments on a
/// bug unless all current and historical duplicate target bugs are within the
/// caller's read authority, preventing deduplication reasoning or audit fields
/// from leaking an inaccessible counterpart's ID or problem statement.
fn redact_inaccessible_duplicate_enrichments(
    bug: &mut crate::db::Bug,
    readable_targets: &std::collections::HashSet<i64>,
) {
    let refs = referenced_duplicate_ids(bug);
    if refs.iter().all(|id| readable_targets.contains(id)) {
        return;
    }
    for enrichment in &mut bug.enrichments {
        if enrichment.kind == "audit"
            && enrichment
                .data_json
                .as_ref()
                .is_some_and(|d| d["field"].as_str() == Some("duplicate_of_id"))
        {
            enrichment.content = Some("Duplicate relationship updated".to_string());
            enrichment.data_json = Some(serde_json::json!({ "field": "duplicate_of_id" }));
        } else if enrichment.kind == "deduplication" {
            enrichment.content = Some("Matched an existing bug".to_string());
            enrichment.data_json = None;
        }
    }
}

/// Loads the bug for one of the raw transcript endpoints.
///
/// Transcripts are narrower than the bug itself. The deduplication stage
/// compares a bug against every other bug in the database and the prompt
/// embeds each candidate's problem statement, so a transcript discloses
/// unrelated bugs by construction. Only a principal who can already read every
/// bug learns nothing new from one; for a subsystem-scoped maintainer it would
/// cross exactly the boundary the rest of this model draws.
///
/// The refusal is 403 rather than 404 because the caller reached this point by
/// passing the read check, so the bug's existence is already known to them.
async fn transcript_bug(
    state: &AppState,
    principal: &Principal,
    query: &BugQuery,
) -> Result<crate::db::Bug, StatusCode> {
    let bug = readable_bug(state, principal, query).await?;
    if !principal.has_global_bug_visibility() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(bug)
}

/// Removes embedded bug summaries the caller may not read, and strips private
/// pre-existing bug artifacts (dismissed related candidates, `preexisting: true`
/// concerns, capability `bugid` slugs, and transcripts containing them) from
/// review payloads when the caller does not hold global bug visibility.
async fn redact_embedded_bugs(
    state: &AppState,
    principal: &Principal,
    payload: &mut serde_json::Value,
) -> Result<(), StatusCode> {
    let had_bugs = payload
        .get("bugs")
        .and_then(|b| b.as_array())
        .is_some_and(|b| !b.is_empty());

    if had_bugs {
        let ids: Vec<i64> = payload
            .get("bugs")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
            .filter_map(|b| b["id"].as_i64())
            .collect();
        let readable = readable_bug_ids(state, principal, &ids).await?;
        if let Some(array) = payload.get_mut("bugs").and_then(|b| b.as_array_mut()) {
            array.retain(|b| b["id"].as_i64().is_some_and(|id| readable.contains(&id)));
        }
    }

    if !principal.has_global_bug_visibility() {
        // Patchset endpoints embed an array under `reviews`; single-review
        // endpoints place `output`/`logs`/`input` at the top level.
        if let Some(reviews) = payload.get_mut("reviews").and_then(|r| r.as_array_mut()) {
            for review in reviews.iter_mut() {
                redact_review_private_preexisting(review, had_bugs);
            }
        } else {
            redact_review_private_preexisting(payload, had_bugs);
        }
    }

    Ok(())
}

/// Strips private pre-existing bug details and capability `bugid` slugs from a
/// single review JSON object (`output`, `logs`, `input`) for callers without
/// global bug visibility.
fn redact_review_private_preexisting(review: &mut serde_json::Value, had_bugs: bool) {
    let Some(obj) = review.as_object_mut() else {
        return;
    };

    let mut touched_private = false;
    let mut removed_reports = ReviewOutputRedaction::default();
    if let Some(output_str) = obj
        .get("output")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    {
        if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(&output_str) {
            removed_reports = redact_review_output_json(&mut parsed);
            if removed_reports.changed {
                touched_private = true;
                if let Ok(serialized) = serde_json::to_string(&parsed) {
                    obj.insert("output".to_string(), serde_json::Value::String(serialized));
                }
            }
        } else if raw_text_mentions_private_bug_data(&output_str) {
            touched_private = true;
            removed_reports.summary_removed = true;
            removed_reports.inline_review_removed = true;
            obj.insert("output".to_string(), serde_json::Value::Null);
        }
    }

    let logs_sensitive = obj
        .get("logs")
        .is_some_and(logs_value_may_contain_private_bugs);
    if had_bugs || touched_private || logs_sensitive {
        for key in ["logs", "input"] {
            if obj.contains_key(key) {
                obj.insert(key.to_string(), serde_json::Value::Null);
            }
        }
    }
    for (key, removed) in [
        ("summary", removed_reports.summary_removed),
        ("inline_review", removed_reports.inline_review_removed),
    ] {
        if removed && obj.contains_key(key) {
            obj.insert(key.to_string(), serde_json::Value::Null);
        }
    }
}

#[derive(Default)]
struct ReviewOutputRedaction {
    changed: bool,
    summary_removed: bool,
    inline_review_removed: bool,
}

/// Tracks whether review-map redaction removed any report findings. Removed
/// review-map metadata, inconclusive candidates, and dismissals do not prove
/// that rendered report text is private.
#[derive(Default)]
struct ReviewMapRedaction {
    changed: bool,
    findings_removed: bool,
}

/// Removes private pre-existing fields from parsed `ai_interactions.output_raw`.
/// Tracks removed reports separately from private metadata and transcripts.
fn redact_review_output_json(output: &mut serde_json::Value) -> ReviewOutputRedaction {
    let Some(map) = output.as_object_mut() else {
        return ReviewOutputRedaction::default();
    };
    let mut changed = false;
    let mut result = ReviewOutputRedaction::default();

    if let Some(removed) = map.remove("related_preexisting_dismissed")
        && !removed.is_null()
        && removed.as_array().is_none_or(|a| !a.is_empty())
    {
        changed = true;
    }

    if let Some(failed) = map.get_mut("failed_stages").and_then(|v| v.as_array_mut()) {
        let before = failed.len();
        failed.retain(|entry| {
            !entry.get("stage").and_then(|v| v.as_str()).is_some_and(
                crate::workflows::related_preexisting::is_related_preexisting_stage_name,
            )
        });
        if failed.len() != before {
            changed = true;
        }
    }

    let mut private_ids = collect_private_preexisting_ids(map);
    let private_premise_removed = collect_private_premise_ids(map, &mut private_ids);
    let premise_text = strip_permitted_premise_text(map, &private_ids);
    changed |= premise_text.changed;

    let mut top_concerns_removed_count = 0usize;
    if let Some(arr) = map.get_mut("concerns").and_then(|v| v.as_array_mut()) {
        let before = arr.len();
        changed |= strip_items_and_bugids(arr, |item| {
            is_private_raw_item(item, &private_ids)
                || has_private_premise_evidence(item, &private_ids)
        });
        top_concerns_removed_count = before.saturating_sub(arr.len());
    }

    let mut top_dismissed_removed = false;
    if let Some(arr) = map
        .get_mut("dismissed_concerns")
        .and_then(|v| v.as_array_mut())
    {
        let before = arr.len();
        changed |= strip_items_and_bugids(arr, |item| {
            is_private_dismissal(item, true, &private_ids)
                || has_private_premise_evidence(item, &private_ids)
        });
        top_dismissed_removed = arr.len() != before;
    }

    let mut private_findings_removed = false;
    if let Some(arr) = map.get_mut("findings").and_then(|v| v.as_array_mut()) {
        let before = arr.len();
        changed |= strip_items_and_bugids(arr, |item| {
            is_private_verified_finding(item, &private_ids)
                || has_private_premise_evidence(item, &private_ids)
        });
        private_findings_removed = arr.len() != before;
    }

    let mut raw_concerns_after: Option<usize> = None;
    let mut raw_concerns_removed = false;
    let mut review_map_findings_removed = false;
    if let Some(rm) = map.get_mut("review_map").and_then(|v| v.as_object_mut()) {
        let before_raw = rm
            .get("raw_concerns")
            .and_then(|v| v.as_array())
            .map(Vec::len);
        let redaction = redact_review_map_json(rm, &private_ids);
        changed |= redaction.changed;
        review_map_findings_removed = redaction.findings_removed;
        let after_raw = rm
            .get("raw_concerns")
            .and_then(|v| v.as_array())
            .map(Vec::len);
        if let (Some(b), Some(a)) = (before_raw, after_raw)
            && a != b
        {
            raw_concerns_removed = true;
            raw_concerns_after = Some(a);
        }
    }

    if map.contains_key("concerns_count") {
        if raw_concerns_removed && let Some(count) = raw_concerns_after {
            map.insert("concerns_count".to_string(), serde_json::json!(count));
        } else if top_concerns_removed_count > 0
            && !map.contains_key("review_map")
            && let Some(prev) = map.get("concerns_count").and_then(|v| v.as_u64())
        {
            // Pre-review_map rows store total raw concerns in concerns_count while
            // top-level concerns holds only preexisting: true items, so decrement by
            // the removed count rather than overwriting with concerns.len().
            let updated = prev.saturating_sub(top_concerns_removed_count as u64);
            map.insert("concerns_count".to_string(), serde_json::json!(updated));
        }
    }

    if top_dismissed_removed
        && map.contains_key("dismissed_concerns_count")
        && let Some(count) = map
            .get("dismissed_concerns")
            .and_then(|v| v.as_array())
            .map(Vec::len)
    {
        map.insert(
            "dismissed_concerns_count".to_string(),
            serde_json::json!(count),
        );
    }

    // Rendered reports may repeat top-level findings and their premise text.
    // `review_map` also stores ordinary pre-existing findings that never enter
    // reports, so a removal there only matters when the top-level findings
    // array is missing and the report text cannot be proven unrelated.
    let findings_array_missing = !matches!(map.get("findings"), Some(serde_json::Value::Array(_)));
    if premise_text.findings_stripped
        || private_findings_removed
        || (findings_array_missing
            && (premise_text.changed || private_premise_removed || review_map_findings_removed))
    {
        // Reports are also stored independently from output_raw in reviews.
        // Sashiko's separate summary stage receives only patch context.
        // Older records without stage provenance may repeat findings.
        let patch_summary = map.get("review_map").is_some_and(|rm| {
            rm["project"] == "sashiko"
                && rm["stages"].as_array().is_some_and(|stages| {
                    stages.iter().any(|stage| {
                        stage["name"] == "summary"
                            && stage["skipped"] == false
                            && stage["error"].is_null()
                    })
                })
        });
        result.summary_removed = !patch_summary;
        result.inline_review_removed = true;
        for key in ["summary", "review_inline", "inline_review"] {
            if key == "summary" && patch_summary {
                continue;
            }
            if let Some(serde_json::Value::String(text)) = map.get_mut(key)
                && !text.is_empty()
            {
                text.clear();
                changed = true;
            }
        }
    }
    result.changed = changed;
    result
}

fn is_private_preexisting_item(item: &serde_json::Value) -> bool {
    item.get("preexisting")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || item.get("outcome").and_then(|v| v.as_str()) == Some("preexisting_concern")
}

/// Partitioned sets of IDs associated with private `preexisting: true` items.
///
/// Keeping verdict, inconclusive, raw-concern, and cluster IDs separate lets
/// redaction propagate strictly upstream without letting a private finding
/// poison a sibling `preexisting: false` finding that shares the same
/// deduplication cluster, inconclusive candidate, or raw concern.
#[derive(Default)]
struct PrivatePreexistingIds {
    verdict_ids: std::collections::HashSet<String>,
    inconclusive_ids: std::collections::HashSet<String>,
    raw_ids: std::collections::HashSet<String>,
    cluster_ids: std::collections::HashSet<String>,
    /// Premise evidence a public post-verification finding may cite because
    /// it settled the provisional pre-existing verdict depending on that
    /// evidence. The evidence records stay private; only the resolving
    /// finding earns the reference. Excluded from `total_len` because it does
    /// not drive the upstream propagation fixpoint.
    permitted_premise: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

impl PrivatePreexistingIds {
    fn total_len(&self) -> usize {
        self.verdict_ids.len()
            + self.inconclusive_ids.len()
            + self.raw_ids.len()
            + self.cluster_ids.len()
    }
}

const OWN_ID_KEYS: [&str; 2] = ["id", "stage_item_id"];
const CLUSTER_SCALAR_KEYS: [&str; 1] = ["cluster_id"];
const CLUSTER_ARRAY_KEYS: [&str; 1] = ["cluster_ids"];
const RAW_REF_ARRAY_KEYS: [&str; 5] = [
    "source_ids",
    "raw_source_ids",
    "raw_concern_ids",
    "raw_dismissed_ids",
    "concern_ids",
];

fn permitted_premise_ids<'a>(
    item: &serde_json::Value,
    private: &'a PrivatePreexistingIds,
) -> Option<&'a std::collections::BTreeSet<String>> {
    // The workflow assigns the verdict ID and copies it into threads.
    // Untrusted aliases cannot grant a sibling's reference permission.
    let id = item
        .get("id")
        .or_else(|| item.get("post_verification_id"))?
        .as_str()?;
    private.permitted_premise.get(id)
}

#[derive(Default)]
struct PremiseTextRedaction {
    changed: bool,
    findings_stripped: bool,
}

// Older outputs copied a private claim and scope onto public findings.
// A reference permit covers the ID alone, including in thread copies.
fn strip_permitted_premise_text(
    map: &mut serde_json::Map<String, serde_json::Value>,
    private: &PrivatePreexistingIds,
) -> PremiseTextRedaction {
    if private.permitted_premise.is_empty() {
        return PremiseTextRedaction::default();
    }
    let strip = |items: Option<&mut serde_json::Value>| {
        let mut changed = false;
        for item in items
            .and_then(serde_json::Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if permitted_premise_ids(item, private).is_some()
                && let Some(object) = item.as_object_mut()
            {
                changed |= object.remove("premise_context").is_some();
            }
        }
        changed
    };
    let findings_stripped = strip(map.get_mut("findings"));
    let mut changed = findings_stripped;
    if let Some(rm) = map.get_mut("review_map") {
        changed |= strip(rm.get_mut("threads"));
        changed |= strip(rm.get_mut("post_verification_findings"));
        changed |= strip(rm.pointer_mut("/post_verification/findings"));
    }
    PremiseTextRedaction {
        changed,
        findings_stripped,
    }
}

fn has_private_premise_evidence(item: &serde_json::Value, private: &PrivatePreexistingIds) -> bool {
    if crate::workflows::premise_conflict::is_false_premise(item) {
        return has_any_array_key(item, &RAW_REF_ARRAY_KEYS, &private.raw_ids)
            || has_any_array_key(
                item,
                &["source_ids", "verification_ids"],
                &private.inconclusive_ids,
            )
            || has_any_str_key(
                item,
                &["inconclusive_id", "verification_id"],
                &private.inconclusive_ids,
            )
            || premise_source_ids(item).any(|id| private.raw_ids.contains(id));
    }
    let permitted = permitted_premise_ids(item, private);
    premise_reference_ids(item)
        .any(|id| private.raw_ids.contains(id) && !permitted.is_some_and(|ids| ids.contains(id)))
}

// Raw sources are premise evidence when a verdict carries a premise reference.
fn premise_reference_ids(item: &serde_json::Value) -> impl Iterator<Item = &str> {
    let include_raw = premise_source_ids(item).next().is_some()
        || crate::workflows::premise_conflict::is_false_premise(item);
    ["premise_source_ids", "raw_source_ids"]
        .into_iter()
        .filter(move |key| *key != "raw_source_ids" || include_raw)
        .flat_map(move |key| {
            item.get(key)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

fn premise_source_ids(item: &serde_json::Value) -> impl Iterator<Item = &str> {
    item.get("premise_source_ids")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

#[derive(Clone, Copy)]
enum PremiseItemKind {
    Finding,
    Inconclusive,
    Raw,
    Dismissal,
    Thread,
}

fn record_private_premise_item(
    item: &serde_json::Value,
    kind: PremiseItemKind,
    private: &mut PrivatePreexistingIds,
) -> bool {
    if !has_private_premise_evidence(item, private) {
        return false;
    }
    // Only the data owner becomes private, not its other evidence or sources.
    match kind {
        PremiseItemKind::Finding => {
            insert_str_keys(item, &canonical_id_key(item), &mut private.verdict_ids);
        }
        PremiseItemKind::Inconclusive => {
            insert_str_keys(item, &canonical_id_key(item), &mut private.inconclusive_ids)
        }
        PremiseItemKind::Raw => insert_str_keys(item, &OWN_ID_KEYS, &mut private.raw_ids),
        PremiseItemKind::Dismissal => {
            insert_str_keys(item, &OWN_ID_KEYS, &mut private.verdict_ids);
            insert_str_keys(item, &OWN_ID_KEYS, &mut private.raw_ids);
        }
        PremiseItemKind::Thread => {
            if item
                .get("post_verification_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| !id.is_empty())
            {
                insert_str_keys(item, &["post_verification_id"], &mut private.verdict_ids);
            } else if item
                .get("verification_kind")
                .and_then(serde_json::Value::as_str)
                == Some("inconclusive")
            {
                insert_str_keys(item, &["verification_id"], &mut private.inconclusive_ids);
            } else {
                insert_str_keys(item, &["verification_id"], &mut private.verdict_ids);
                insert_array_keys(item, &["verification_ids"], &mut private.verdict_ids);
            }
        }
    }
    true
}

fn collect_premise_items<'a>(
    map: &'a serde_json::Map<String, serde_json::Value>,
    fields: &[(&str, PremiseItemKind)],
    items: &mut Vec<(&'a serde_json::Value, PremiseItemKind)>,
) {
    for (key, kind) in fields {
        if let Some(array) = map.get(*key).and_then(serde_json::Value::as_array) {
            items.extend(array.iter().map(|item| (item, *kind)));
        }
    }
}

fn collect_private_premise_ids(
    map: &serde_json::Map<String, serde_json::Value>,
    private: &mut PrivatePreexistingIds,
) -> bool {
    use PremiseItemKind::{Dismissal, Finding, Inconclusive, Raw, Thread};
    let mut items = Vec::new();
    collect_premise_items(
        map,
        &[
            ("findings", Finding),
            ("concerns", Raw),
            ("dismissed_concerns", Dismissal),
        ],
        &mut items,
    );
    if let Some(rm) = map.get("review_map").and_then(serde_json::Value::as_object) {
        collect_premise_items(
            rm,
            &[
                ("raw_concerns", Raw),
                ("raw_dismissed_concerns", Raw),
                ("threads", Thread),
                ("verification_findings", Finding),
                ("post_verification_findings", Finding),
                ("inconclusive_concerns", Inconclusive),
                ("hard_cases", Inconclusive),
                ("verification_dismissed", Dismissal),
                ("post_verification_dismissed", Dismissal),
            ],
            &mut items,
        );
        for section in ["verification", "post_verification"] {
            if let Some(section) = rm.get(section).and_then(serde_json::Value::as_object) {
                collect_premise_items(
                    section,
                    &[
                        ("findings", Finding),
                        ("inconclusive_concerns", Inconclusive),
                        ("hard_cases", Inconclusive),
                        ("dismissed_concerns", Dismissal),
                    ],
                    &mut items,
                );
            }
        }
        if let Some(clusters) = rm
            .get("deduplicated_clusters")
            .and_then(serde_json::Value::as_array)
        {
            for cluster in clusters.iter().filter_map(serde_json::Value::as_object) {
                collect_premise_items(
                    cluster,
                    &[("concerns", Raw), ("dismissed_concerns", Raw)],
                    &mut items,
                );
            }
        }
    }
    let mut dependents: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::new();
    for (index, (item, _)) in items.iter().enumerate() {
        for id in premise_reference_ids(item) {
            dependents.entry(id).or_default().push(index);
        }
    }
    let mut pending: std::collections::VecDeque<String> = private.raw_ids.iter().cloned().collect();
    let mut processed = vec![false; items.len()];
    let mut found = false;
    // A false premise may inherit private source IDs alongside an unrelated
    // public premise. Record the owner so copies without metadata disappear.
    for &(item, kind) in &items {
        if crate::workflows::premise_conflict::is_false_premise(item) {
            found |= record_private_premise_item(item, kind, private);
        }
    }
    // Process each owner once, including cycles, without rescanning unrelated items.
    while let Some(id) = pending.pop_front() {
        for index in dependents.remove(id.as_str()).into_iter().flatten() {
            let (item, kind) = items[index];
            if permitted_premise_ids(item, private).is_some_and(|ids| ids.contains(&id))
                || std::mem::replace(&mut processed[index], true)
            {
                continue;
            }
            found |= record_private_premise_item(item, kind, private);
            if matches!(kind, Raw | Dismissal) {
                for key in OWN_ID_KEYS {
                    if let Some(id) = item.get(key).and_then(serde_json::Value::as_str)
                        && !id.is_empty()
                    {
                        pending.push_back(id.to_string());
                    }
                }
            }
        }
    }
    found
}

fn insert_str_keys(
    item: &serde_json::Value,
    keys: &[&str],
    ids: &mut std::collections::HashSet<String>,
) {
    for key in keys {
        if let Some(s) = item.get(*key).and_then(|v| v.as_str())
            && !s.is_empty()
        {
            ids.insert(s.to_string());
        }
    }
}

fn insert_array_keys(
    item: &serde_json::Value,
    keys: &[&str],
    ids: &mut std::collections::HashSet<String>,
) {
    for key in keys {
        if let Some(arr) = item.get(*key).and_then(|v| v.as_array()) {
            for s in arr.iter().filter_map(|v| v.as_str()) {
                if !s.is_empty() {
                    ids.insert(s.to_string());
                }
            }
        }
    }
}

fn has_any_str_key(
    item: &serde_json::Value,
    keys: &[&str],
    ids: &std::collections::HashSet<String>,
) -> bool {
    if ids.is_empty() {
        return false;
    }
    keys.iter().any(|key| {
        item.get(*key)
            .and_then(|v| v.as_str())
            .is_some_and(|s| ids.contains(s))
    })
}

fn has_any_array_key(
    item: &serde_json::Value,
    keys: &[&str],
    ids: &std::collections::HashSet<String>,
) -> bool {
    if ids.is_empty() {
        return false;
    }
    keys.iter().any(|key| {
        item.get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .any(|s| ids.contains(s))
            })
    })
}

fn has_own_id_in(item: &serde_json::Value, ids: &std::collections::HashSet<String>) -> bool {
    has_any_str_key(item, &OWN_ID_KEYS, ids)
}

fn has_any_non_empty_array_key(item: &serde_json::Value, keys: &[&str]) -> bool {
    keys.iter().any(|key| {
        item.get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|arr| arr.iter().filter_map(|v| v.as_str()).any(|s| !s.is_empty()))
    })
}

/// Verified findings are redacted only when marked `preexisting: true` or when
/// their own verdict ID (`id`/`stage_item_id`) belongs to a private verdict.
/// Shared `cluster_ids` or `source_ids` never redact a public finding.
fn is_private_verified_finding(item: &serde_json::Value, private: &PrivatePreexistingIds) -> bool {
    is_private_preexisting_item(item) || has_own_id_in(item, &private.verdict_ids)
}

fn record_private_finding_refs(
    item: &serde_json::Value,
    is_post_verification: bool,
    private: &mut PrivatePreexistingIds,
) {
    insert_str_keys(item, &OWN_ID_KEYS, &mut private.verdict_ids);
    insert_str_keys(item, &CLUSTER_SCALAR_KEYS, &mut private.cluster_ids);
    insert_array_keys(item, &CLUSTER_ARRAY_KEYS, &mut private.cluster_ids);
    insert_str_keys(item, &["inconclusive_id"], &mut private.inconclusive_ids);
    if is_post_verification
        || item
            .get("post_verification_stage")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
        || item
            .get("origin")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.starts_with("post-verification"))
    {
        insert_array_keys(item, &["source_ids"], &mut private.inconclusive_ids);
    }
    insert_array_keys(item, &RAW_REF_ARRAY_KEYS, &mut private.raw_ids);
}

/// Verification assigns the canonical ID. A stale model-provided alias
/// must not connect an unrelated inconclusive verdict to private evidence.
fn canonical_id_key(item: &serde_json::Value) -> [&'static str; 1] {
    if item
        .get("id")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.is_empty())
    {
        ["id"]
    } else {
        ["stage_item_id"]
    }
}

fn is_private_inconclusive(item: &serde_json::Value, private: &PrivatePreexistingIds) -> bool {
    if is_private_preexisting_item(item)
        || has_any_str_key(item, &canonical_id_key(item), &private.inconclusive_ids)
        || has_any_str_key(item, &canonical_id_key(item), &private.verdict_ids)
        || has_any_array_key(item, &RAW_REF_ARRAY_KEYS, &private.raw_ids)
    {
        return true;
    }
    !has_any_non_empty_array_key(item, &RAW_REF_ARRAY_KEYS)
        && (has_any_str_key(item, &CLUSTER_SCALAR_KEYS, &private.cluster_ids)
            || has_any_array_key(item, &CLUSTER_ARRAY_KEYS, &private.cluster_ids))
}

fn record_private_inconclusive_refs(item: &serde_json::Value, private: &mut PrivatePreexistingIds) {
    insert_str_keys(item, &canonical_id_key(item), &mut private.inconclusive_ids);
    insert_str_keys(item, &CLUSTER_SCALAR_KEYS, &mut private.cluster_ids);
    insert_array_keys(item, &CLUSTER_ARRAY_KEYS, &mut private.cluster_ids);
    insert_array_keys(item, &RAW_REF_ARRAY_KEYS, &mut private.raw_ids);
}

fn is_private_dismissal(
    item: &serde_json::Value,
    is_post_verification: bool,
    private: &PrivatePreexistingIds,
) -> bool {
    is_private_preexisting_item(item)
        || has_own_id_in(item, &private.verdict_ids)
        || has_own_id_in(item, &private.raw_ids)
        || has_any_str_key(item, &["inconclusive_id"], &private.inconclusive_ids)
        || (is_post_verification
            && has_any_array_key(item, &["source_ids"], &private.inconclusive_ids))
        || has_any_array_key(item, &RAW_REF_ARRAY_KEYS, &private.raw_ids)
}

fn record_private_dismissal_refs(
    item: &serde_json::Value,
    is_post_verification: bool,
    private: &mut PrivatePreexistingIds,
) {
    insert_str_keys(item, &OWN_ID_KEYS, &mut private.verdict_ids);
    insert_str_keys(item, &CLUSTER_SCALAR_KEYS, &mut private.cluster_ids);
    insert_array_keys(item, &CLUSTER_ARRAY_KEYS, &mut private.cluster_ids);
    insert_str_keys(item, &["inconclusive_id"], &mut private.inconclusive_ids);
    if is_post_verification {
        insert_array_keys(item, &["source_ids"], &mut private.inconclusive_ids);
    }
    insert_array_keys(item, &RAW_REF_ARRAY_KEYS, &mut private.raw_ids);
}

fn is_private_raw_item(item: &serde_json::Value, private: &PrivatePreexistingIds) -> bool {
    is_private_preexisting_item(item)
        || has_own_id_in(item, &private.raw_ids)
        || has_own_id_in(item, &private.verdict_ids)
        || has_any_str_key(item, &["inconclusive_id"], &private.inconclusive_ids)
        || has_any_array_key(item, &RAW_REF_ARRAY_KEYS, &private.raw_ids)
}

fn record_private_raw_refs(item: &serde_json::Value, private: &mut PrivatePreexistingIds) {
    insert_str_keys(item, &OWN_ID_KEYS, &mut private.raw_ids);
    if is_private_preexisting_item(item) {
        insert_str_keys(item, &OWN_ID_KEYS, &mut private.verdict_ids);
    }
    insert_str_keys(item, &CLUSTER_SCALAR_KEYS, &mut private.cluster_ids);
    insert_array_keys(item, &CLUSTER_ARRAY_KEYS, &mut private.cluster_ids);
    insert_str_keys(item, &["inconclusive_id"], &mut private.inconclusive_ids);
    if item
        .get("post_verification_stage")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
        || item
            .get("origin")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.starts_with("post-verification"))
    {
        insert_array_keys(item, &["source_ids"], &mut private.inconclusive_ids);
    }
    insert_array_keys(item, &RAW_REF_ARRAY_KEYS, &mut private.raw_ids);
}

fn is_private_thread(thread: &serde_json::Value, private: &PrivatePreexistingIds) -> bool {
    if is_private_preexisting_item(thread) {
        return true;
    }
    // A verified public finding thread (`outcome == "finding"`, not marked
    // preexisting) is redacted only if its own verdict ID is private, never
    // because it shares raw concerns or an inconclusive candidate with a
    // pre-existing sibling.
    if thread.get("outcome").and_then(|v| v.as_str()) == Some("finding") {
        if let Some(pvid) = thread
            .get("post_verification_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            return private.verdict_ids.contains(pvid);
        }
        return has_any_str_key(
            thread,
            &["verification_id", "id", "stage_item_id"],
            &private.verdict_ids,
        ) || has_any_array_key(thread, &["verification_ids"], &private.verdict_ids);
    }
    has_any_str_key(
        thread,
        &[
            "post_verification_id",
            "verification_id",
            "id",
            "stage_item_id",
        ],
        &private.verdict_ids,
    ) || has_any_array_key(thread, &["verification_ids"], &private.verdict_ids)
        || has_any_str_key(
            thread,
            &["verification_id", "inconclusive_id", "id"],
            &private.inconclusive_ids,
        )
        || has_any_array_key(thread, &["verification_ids"], &private.inconclusive_ids)
        || has_any_array_key(thread, &RAW_REF_ARRAY_KEYS, &private.raw_ids)
        || has_any_str_key(thread, &CLUSTER_SCALAR_KEYS, &private.cluster_ids)
        || has_any_array_key(thread, &CLUSTER_ARRAY_KEYS, &private.cluster_ids)
}

fn record_private_thread_refs(thread: &serde_json::Value, private: &mut PrivatePreexistingIds) {
    let has_pv_id = thread
        .get("post_verification_id")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    insert_str_keys(thread, &["post_verification_id"], &mut private.verdict_ids);
    let verif_is_inconclusive = has_pv_id
        || matches!(
            thread.get("verification_kind").and_then(|v| v.as_str()),
            Some("inconclusive" | "hard_case")
        );
    if verif_is_inconclusive {
        insert_str_keys(
            thread,
            &["verification_id", "inconclusive_id"],
            &mut private.inconclusive_ids,
        );
        insert_array_keys(thread, &["verification_ids"], &mut private.inconclusive_ids);
    } else {
        insert_str_keys(
            thread,
            &["verification_id", "id", "stage_item_id"],
            &mut private.verdict_ids,
        );
        insert_array_keys(thread, &["verification_ids"], &mut private.verdict_ids);
    }
    insert_str_keys(thread, &CLUSTER_SCALAR_KEYS, &mut private.cluster_ids);
    insert_array_keys(thread, &CLUSTER_ARRAY_KEYS, &mut private.cluster_ids);
    insert_array_keys(thread, &RAW_REF_ARRAY_KEYS, &mut private.raw_ids);
}

fn cluster_has_private_nested_item(
    cluster: &serde_json::Value,
    private: &PrivatePreexistingIds,
) -> bool {
    for key in ["concerns", "dismissed_concerns"] {
        if let Some(items) = cluster.get(key).and_then(|v| v.as_array())
            && items.iter().any(|c| {
                is_private_preexisting_item(c)
                    || has_own_id_in(c, &private.raw_ids)
                    || has_private_premise_evidence(c, private)
            })
        {
            return true;
        }
    }
    false
}

fn collect_public_finding_raw_ids(
    map: &serde_json::Map<String, serde_json::Value>,
    private: &PrivatePreexistingIds,
) -> std::collections::HashSet<String> {
    let mut public_raw = std::collections::HashSet::new();
    let mut visit_findings = |arr: &[serde_json::Value]| {
        for item in arr {
            if !is_private_verified_finding(item, private) {
                insert_array_keys(item, &RAW_REF_ARRAY_KEYS, &mut public_raw);
            }
        }
    };
    if let Some(arr) = map.get("findings").and_then(|v| v.as_array()) {
        visit_findings(arr);
    }
    if let Some(rm) = map.get("review_map").and_then(|v| v.as_object()) {
        for key in ["verification_findings", "post_verification_findings"] {
            if let Some(arr) = rm.get(key).and_then(|v| v.as_array()) {
                visit_findings(arr);
            }
        }
        for section in ["verification", "post_verification"] {
            if let Some(arr) = rm
                .get(section)
                .and_then(|v| v.get("findings"))
                .and_then(|v| v.as_array())
            {
                visit_findings(arr);
            }
        }
        if let Some(threads) = rm.get("threads").and_then(|v| v.as_array()) {
            for t in threads {
                if t.get("outcome").and_then(|v| v.as_str()) == Some("finding")
                    && !is_private_thread(t, private)
                {
                    insert_array_keys(t, &RAW_REF_ARRAY_KEYS, &mut public_raw);
                }
            }
        }
    }
    public_raw
}

fn collect_private_from_clusters(
    clusters: &[serde_json::Value],
    public_raw_ids: &std::collections::HashSet<String>,
    private: &mut PrivatePreexistingIds,
) {
    for cluster in clusters {
        let cluster_directly_private = is_private_preexisting_item(cluster)
            || has_own_id_in(cluster, &private.cluster_ids)
            || has_own_id_in(cluster, &private.raw_ids);
        let has_private_member = has_any_array_key(cluster, &["source_ids"], &private.raw_ids)
            || cluster_has_private_nested_item(cluster, private);
        if !cluster_directly_private && !has_private_member {
            continue;
        }
        // Any cluster touching a private item is stripped so its LLM-generated
        // title cannot leak the pre-existing bug, while sibling raw concerns
        // explicitly referenced by a public finding remain intact.
        insert_str_keys(cluster, &OWN_ID_KEYS, &mut private.cluster_ids);
        if cluster_directly_private
            && let Some(sids) = cluster.get("source_ids").and_then(|v| v.as_array())
        {
            for sid in sids.iter().filter_map(|v| v.as_str()) {
                if !sid.is_empty() && !public_raw_ids.contains(sid) {
                    private.raw_ids.insert(sid.to_string());
                }
            }
        }
        for key in ["concerns", "dismissed_concerns"] {
            if let Some(items) = cluster.get(key).and_then(|v| v.as_array()) {
                for c in items {
                    if is_private_preexisting_item(c)
                        || has_own_id_in(c, &private.raw_ids)
                        || (cluster_directly_private && !has_own_id_in(c, public_raw_ids))
                    {
                        insert_str_keys(c, &OWN_ID_KEYS, &mut private.raw_ids);
                    }
                }
            }
        }
    }
}

/// Collects verdict, inconclusive, raw-concern, and cluster IDs linked to any
/// `preexisting: true` item across top-level outputs and `review_map` subfields
/// so upstream items reclassified as pre-existing during verification are
/// stripped without poisoning sibling `preexisting: false` findings.
///
/// A public post-verification finding that settled a provisional pre-existing
/// verdict may cite that verdict's evidence; the evidence stays private and
/// only the resolving finding earns the reference.
fn collect_private_preexisting_ids(
    map: &serde_json::Map<String, serde_json::Value>,
) -> PrivatePreexistingIds {
    let mut private = PrivatePreexistingIds {
        permitted_premise: collect_permitted_premise_ids(map),
        ..PrivatePreexistingIds::default()
    };
    // Iterate until fixpoint (bounded at 4 passes) so downstream -> inconclusive
    // -> cluster -> raw_concern chains propagate completely.
    for _ in 0..4 {
        let before = private.total_len();
        if let Some(arr) = map.get("findings").and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_verified_finding(item, &private) {
                    record_private_finding_refs(item, false, &mut private);
                }
            }
        }
        if let Some(arr) = map.get("concerns").and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_raw_item(item, &private) {
                    record_private_raw_refs(item, &mut private);
                }
            }
        }
        if let Some(arr) = map.get("dismissed_concerns").and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_dismissal(item, true, &private) {
                    record_private_dismissal_refs(item, true, &mut private);
                }
            }
        }
        if let Some(rm) = map.get("review_map").and_then(|v| v.as_object()) {
            collect_private_ids_from_review_map(rm, map, &mut private);
        }
        if private.total_len() == before {
            break;
        }
    }
    private
}

/// Only the finding that resolves an inconclusive verdict may cite its
/// evidence. Keep the upstream IDs private even when a permit is granted.
fn collect_permitted_premise_ids(
    map: &serde_json::Map<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, std::collections::BTreeSet<String>> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut permitted = BTreeMap::<String, BTreeSet<String>>::new();
    let Some(rm) = map.get("review_map").and_then(serde_json::Value::as_object) else {
        return permitted;
    };
    let entries = |section: &str, key: &str, legacy: &str| {
        [rm.get(section).and_then(|v| v.get(key)), rm.get(legacy)]
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_array)
            .flatten()
    };
    let mut sources = BTreeMap::<&str, BTreeSet<&str>>::new();
    for key in ["inconclusive_concerns", "hard_cases"] {
        for verdict in entries("verification", key, key).filter(|v| is_private_preexisting_item(v))
        {
            // Legacy aliases must never grant access to another verdict's evidence.
            if let Some(id) = verdict.get("id").and_then(serde_json::Value::as_str) {
                sources.entry(id.trim()).or_default().extend(
                    ["source_ids", "raw_source_ids"]
                        .iter()
                        .filter_map(|k| verdict.get(*k)?.as_array())
                        .flatten()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::trim),
                );
            }
        }
    }
    for finding in entries(
        "post_verification",
        "findings",
        "post_verification_findings",
    ) {
        if is_private_preexisting_item(finding)
            || crate::workflows::premise_conflict::is_false_premise(finding)
        {
            continue;
        }
        let resolved = finding
            .get("source_ids")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .filter_map(|id| sources.get(id.trim()))
            .collect::<Vec<_>>();
        for raw in premise_reference_ids(finding)
            .filter(|raw| resolved.iter().any(|ids| ids.contains(raw)))
        {
            if let Some(id) = finding
                .get("id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
            {
                permitted
                    .entry(id.to_owned())
                    .or_default()
                    .insert(raw.to_owned());
            }
        }
    }
    permitted
}

fn collect_private_ids_from_review_map(
    rm: &serde_json::Map<String, serde_json::Value>,
    root: &serde_json::Map<String, serde_json::Value>,
    private: &mut PrivatePreexistingIds,
) {
    for (section, is_post_verification) in [("post_verification", true), ("verification", false)] {
        if let Some(sec) = rm.get(section).and_then(|v| v.as_object()) {
            if let Some(arr) = sec.get("findings").and_then(|v| v.as_array()) {
                for item in arr {
                    if is_private_verified_finding(item, private) {
                        record_private_finding_refs(item, is_post_verification, private);
                    }
                }
            }
            if !is_post_verification {
                for ic_key in ["inconclusive_concerns", "hard_cases"] {
                    if let Some(arr) = sec.get(ic_key).and_then(|v| v.as_array()) {
                        for item in arr {
                            if is_private_inconclusive(item, private) {
                                record_private_inconclusive_refs(item, private);
                            }
                        }
                    }
                }
            }
            if let Some(arr) = sec.get("dismissed_concerns").and_then(|v| v.as_array()) {
                for item in arr {
                    if is_private_dismissal(item, is_post_verification, private) {
                        record_private_dismissal_refs(item, is_post_verification, private);
                    }
                }
            }
        }
    }
    // Legacy flat review_map aliases supported by the web UI.
    for (key, is_post_verification) in [
        ("post_verification_findings", true),
        ("verification_findings", false),
    ] {
        if let Some(arr) = rm.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_verified_finding(item, private) {
                    record_private_finding_refs(item, is_post_verification, private);
                }
            }
        }
    }
    for key in ["inconclusive_concerns", "hard_cases"] {
        if let Some(arr) = rm.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_inconclusive(item, private) {
                    record_private_inconclusive_refs(item, private);
                }
            }
        }
    }
    for (key, is_post_verification) in [
        ("post_verification_dismissed", true),
        ("verification_dismissed", false),
    ] {
        if let Some(arr) = rm.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_dismissal(item, is_post_verification, private) {
                    record_private_dismissal_refs(item, is_post_verification, private);
                }
            }
        }
    }
    if let Some(threads) = rm.get("threads").and_then(|v| v.as_array()) {
        for thread in threads {
            if is_private_thread(thread, private) {
                record_private_thread_refs(thread, private);
            }
        }
    }
    for key in ["raw_concerns", "raw_dismissed_concerns"] {
        if let Some(arr) = rm.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if is_private_raw_item(item, private) {
                    record_private_raw_refs(item, private);
                }
            }
        }
    }
    if let Some(clusters) = rm.get("deduplicated_clusters").and_then(|v| v.as_array()) {
        let public_raw_ids = collect_public_finding_raw_ids(root, private);
        collect_private_from_clusters(clusters, &public_raw_ids, private);
    }
}

fn redact_review_map_json(
    rm: &mut serde_json::Map<String, serde_json::Value>,
    private_ids: &PrivatePreexistingIds,
) -> ReviewMapRedaction {
    let mut changed = false;
    let mut findings_removed = false;

    if let Some(removed) = rm.remove("related_preexisting_dismissed")
        && !removed.is_null()
        && removed.as_array().is_none_or(|a| !a.is_empty())
    {
        changed = true;
    }

    if let Some(stages) = rm.get_mut("stages").and_then(|v| v.as_array_mut()) {
        let before = stages.len();
        stages.retain(|stage| {
            !stage.get("name").and_then(|v| v.as_str()).is_some_and(
                crate::workflows::related_preexisting::is_related_preexisting_stage_name,
            )
        });
        if stages.len() != before {
            changed = true;
        }
    }

    for key in ["raw_concerns", "raw_dismissed_concerns"] {
        if let Some(arr) = rm.get_mut(key).and_then(|v| v.as_array_mut()) {
            changed |= strip_items_and_bugids(arr, |item| {
                is_private_raw_item(item, private_ids)
                    || has_private_premise_evidence(item, private_ids)
            });
        }
    }
    if let Some(arr) = rm.get_mut("threads").and_then(|v| v.as_array_mut()) {
        changed |= strip_items_and_bugids(arr, |item| {
            is_private_thread(item, private_ids) || has_private_premise_evidence(item, private_ids)
        });
    }

    for (section, is_post_verification) in [("verification", false), ("post_verification", true)] {
        if let Some(sec) = rm.get_mut(section).and_then(|v| v.as_object_mut()) {
            if let Some(arr) = sec.get_mut("findings").and_then(|v| v.as_array_mut()) {
                let before = arr.len();
                changed |= strip_items_and_bugids(arr, |item| {
                    is_private_verified_finding(item, private_ids)
                        || has_private_premise_evidence(item, private_ids)
                });
                findings_removed |= arr.len() != before;
            }
            if !is_post_verification {
                for ic_key in ["inconclusive_concerns", "hard_cases"] {
                    if let Some(arr) = sec.get_mut(ic_key).and_then(|v| v.as_array_mut()) {
                        changed |= strip_items_and_bugids(arr, |item| {
                            is_private_inconclusive(item, private_ids)
                                || has_private_premise_evidence(item, private_ids)
                        });
                    }
                }
            }
            if let Some(arr) = sec
                .get_mut("dismissed_concerns")
                .and_then(|v| v.as_array_mut())
            {
                changed |= strip_items_and_bugids(arr, |item| {
                    is_private_dismissal(item, is_post_verification, private_ids)
                        || has_private_premise_evidence(item, private_ids)
                });
            }
        }
    }

    for key in ["verification_findings", "post_verification_findings"] {
        if let Some(arr) = rm.get_mut(key).and_then(|v| v.as_array_mut()) {
            let before = arr.len();
            changed |= strip_items_and_bugids(arr, |item| {
                is_private_verified_finding(item, private_ids)
                    || has_private_premise_evidence(item, private_ids)
            });
            findings_removed |= arr.len() != before;
        }
    }
    for key in ["inconclusive_concerns", "hard_cases"] {
        if let Some(arr) = rm.get_mut(key).and_then(|v| v.as_array_mut()) {
            changed |= strip_items_and_bugids(arr, |item| {
                is_private_inconclusive(item, private_ids)
                    || has_private_premise_evidence(item, private_ids)
            });
        }
    }
    for (key, is_post_verification) in [
        ("verification_dismissed", false),
        ("post_verification_dismissed", true),
    ] {
        if let Some(arr) = rm.get_mut(key).and_then(|v| v.as_array_mut()) {
            changed |= strip_items_and_bugids(arr, |item| {
                is_private_dismissal(item, is_post_verification, private_ids)
                    || has_private_premise_evidence(item, private_ids)
            });
        }
    }

    if let Some(clusters) = rm
        .get_mut("deduplicated_clusters")
        .and_then(|v| v.as_array_mut())
    {
        clusters.retain_mut(|cluster| {
            if is_private_preexisting_item(cluster)
                || has_own_id_in(cluster, &private_ids.cluster_ids)
                || has_own_id_in(cluster, &private_ids.raw_ids)
                || has_any_array_key(cluster, &["source_ids"], &private_ids.raw_ids)
                || cluster_has_private_nested_item(cluster, private_ids)
            {
                changed = true;
                return false;
            }
            if let Some(obj) = cluster.as_object_mut() {
                if obj.remove("bugid").is_some() {
                    changed = true;
                }
                for key in ["concerns", "dismissed_concerns"] {
                    if let Some(items) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
                        changed |= strip_items_and_bugids(items, |item| {
                            is_private_raw_item(item, private_ids)
                                || has_private_premise_evidence(item, private_ids)
                        });
                    }
                }
            }
            true
        });
    }

    if changed {
        recompute_redacted_stage_counts(rm);
    }

    ReviewMapRedaction {
        changed,
        findings_removed,
    }
}

fn collect_rm_section_items(
    rm: &serde_json::Map<String, serde_json::Value>,
    section: &str,
    subkey: &str,
    legacy_key: &str,
) -> (bool, Vec<serde_json::Value>) {
    let mut present = false;
    let mut items = Vec::new();
    if let Some(arr) = rm
        .get(section)
        .and_then(|v| v.get(subkey))
        .and_then(|v| v.as_array())
    {
        present = true;
        items.extend(arr.iter().cloned());
    }
    if let Some(arr) = rm.get(legacy_key).and_then(|v| v.as_array()) {
        present = true;
        items.extend(arr.iter().cloned());
    }
    (present, items)
}

fn matches_verification_stage(item: &serde_json::Value, stage_name: &str) -> bool {
    let origin = item
        .get("verification_stage")
        .or_else(|| item.get("origin"))
        .and_then(|v| v.as_str());
    match origin {
        Some(s) => s == stage_name,
        None => stage_name == "verification",
    }
}

fn matches_post_verification_stage(item: &serde_json::Value, stage_name: &str) -> bool {
    item.get("post_verification_stage")
        .or_else(|| item.get("origin"))
        .and_then(|v| v.as_str())
        == Some(stage_name)
}

/// Recomputes `review_map.stages[*].concerns_count` and `dismissed_count` from
/// the surviving redacted arrays so redacted pre-existing items do not leak
/// through per-stage telemetry counts.
fn recompute_redacted_stage_counts(rm: &mut serde_json::Map<String, serde_json::Value>) {
    let clusters_len = rm
        .get("deduplicated_clusters")
        .and_then(|v| v.as_array())
        .map(Vec::len);
    let has_raw_concerns = rm.get("raw_concerns").is_some_and(|v| v.is_array());
    let raw_concerns = rm
        .get("raw_concerns")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let has_raw_dismissed = rm
        .get("raw_dismissed_concerns")
        .is_some_and(|v| v.is_array());
    let raw_dismissed = rm
        .get("raw_dismissed_concerns")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let (has_vf, vf_items) =
        collect_rm_section_items(rm, "verification", "findings", "verification_findings");
    let (has_ic_a, mut ic_items) = collect_rm_section_items(
        rm,
        "verification",
        "inconclusive_concerns",
        "inconclusive_concerns",
    );
    let (has_ic_b, hc_items) =
        collect_rm_section_items(rm, "verification", "hard_cases", "hard_cases");
    ic_items.extend(hc_items);
    let has_verif_kept = has_vf || has_ic_a || has_ic_b;
    let (has_vd, vd_items) = collect_rm_section_items(
        rm,
        "verification",
        "dismissed_concerns",
        "verification_dismissed",
    );
    let (has_pvf, pvf_items) = collect_rm_section_items(
        rm,
        "post_verification",
        "findings",
        "post_verification_findings",
    );
    let (has_pvd, pvd_items) = collect_rm_section_items(
        rm,
        "post_verification",
        "dismissed_concerns",
        "post_verification_dismissed",
    );

    let Some(stages) = rm.get_mut("stages").and_then(|v| v.as_array_mut()) else {
        return;
    };
    for stage in stages.iter_mut() {
        let Some(obj) = stage.as_object_mut() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(str::to_string) else {
            continue;
        };
        let (next_c, next_d) = if name == "deduplication" {
            (clusters_len, None)
        } else if name == "verification" || name.starts_with("verification-") {
            let kept = has_verif_kept.then(|| {
                vf_items
                    .iter()
                    .filter(|f| matches_verification_stage(f, &name))
                    .count()
                    .saturating_add(
                        ic_items
                            .iter()
                            .filter(|h| matches_verification_stage(h, &name))
                            .count(),
                    )
            });
            let dismissed = has_vd.then(|| {
                vd_items
                    .iter()
                    .filter(|d| matches_verification_stage(d, &name))
                    .count()
            });
            (kept, dismissed)
        } else if name.starts_with("post-verification") {
            let confirmed = has_pvf.then(|| {
                pvf_items
                    .iter()
                    .filter(|f| matches_post_verification_stage(f, &name))
                    .count()
            });
            let dismissed = has_pvd.then(|| {
                pvd_items
                    .iter()
                    .filter(|d| matches_post_verification_stage(d, &name))
                    .count()
            });
            (confirmed, dismissed)
        } else {
            let concerns = has_raw_concerns.then(|| {
                raw_concerns
                    .iter()
                    .filter(|c| c.get("stage").and_then(|v| v.as_str()) == Some(name.as_str()))
                    .count()
            });
            let dismissed = has_raw_dismissed.then(|| {
                raw_dismissed
                    .iter()
                    .filter(|d| d.get("stage").and_then(|v| v.as_str()) == Some(name.as_str()))
                    .count()
            });
            (concerns, dismissed)
        };
        if let Some(count) = next_c
            && obj.contains_key("concerns_count")
        {
            obj.insert("concerns_count".to_string(), serde_json::json!(count));
        }
        if let Some(count) = next_d
            && obj.contains_key("dismissed_count")
        {
            obj.insert("dismissed_count".to_string(), serde_json::json!(count));
        }
    }
}

fn strip_items_and_bugids(
    items: &mut Vec<serde_json::Value>,
    should_remove: impl Fn(&serde_json::Value) -> bool,
) -> bool {
    let mut changed = false;
    items.retain_mut(|item| {
        if should_remove(item) {
            changed = true;
            return false;
        }
        if let Some(obj) = item.as_object_mut()
            && obj.remove("bugid").is_some()
        {
            changed = true;
        }
        true
    });
    changed
}

fn raw_text_mentions_private_bug_data(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("related_preexisting_dismissed")
        || lower.contains("related-preexisting-")
        || lower.contains("pick related pre-existing bugs")
        || lower.contains("already-verified pre-existing bugs")
        || lower.contains("security_sensitivity")
        || lower.contains("securitysensitive")
        || lower.contains("\"bugid\"")
        || lower.contains("\\\"bugid\\\"")
}

fn assistant_text_has_preexisting_true(text: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = b"preexisting";
    let mut pos = 0;
    while let Some(idx) = text[pos..].find("preexisting") {
        let mut i = pos + idx + needle.len();
        // Skip optional closing quote/backslash before ':'
        while i < bytes.len() && matches!(bytes[i], b'\\' | b'"' | b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b':' {
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            if bytes[i..].starts_with(b"true") {
                return true;
            }
        }
        pos += idx + needle.len();
    }
    false
}

fn logs_value_may_contain_private_bugs(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                json_logs_contain_private_bugs(&parsed, false)
            } else {
                raw_text_mentions_private_bug_data(s)
            }
        }
        other => json_logs_contain_private_bugs(other, false),
    }
}

fn json_logs_contain_private_bugs(val: &serde_json::Value, in_assistant: bool) -> bool {
    match val {
        serde_json::Value::String(s) => {
            raw_text_mentions_private_bug_data(s)
                || (in_assistant && assistant_text_has_preexisting_true(s))
        }
        serde_json::Value::Array(arr) => arr
            .iter()
            .any(|v| json_logs_contain_private_bugs(v, in_assistant)),
        serde_json::Value::Object(map) => {
            for name_key in ["stage", "stage_name", "name"] {
                if let Some(stage) = map.get(name_key).and_then(|v| v.as_str())
                    && crate::workflows::related_preexisting::is_related_preexisting_stage_name(
                        stage,
                    )
                {
                    return true;
                }
            }
            if map.contains_key("related_preexisting_dismissed")
                || map.contains_key("security_sensitivity")
                || map.contains_key("security_reasoning")
                || map.contains_key("bugid")
            {
                return true;
            }
            if in_assistant
                && map
                    .get("preexisting")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            {
                return true;
            }
            let next_assistant = in_assistant
                || map.get("role").and_then(|v| v.as_str()).is_some_and(|r| {
                    r.eq_ignore_ascii_case("assistant") || r.eq_ignore_ascii_case("model")
                });
            map.values()
                .any(|v| json_logs_contain_private_bugs(v, next_assistant))
        }
        _ => false,
    }
}

fn attach_security_fields(
    bug: &crate::db::Bug,
    val: &mut serde_json::Value,
    include_full_evaluation: bool,
) {
    val["security_score"] = serde_json::to_value(bug.security_score()).unwrap();
    val["security_score_tenths"] = serde_json::to_value(bug.security_score_tenths()).unwrap();
    val["security_rating"] = serde_json::to_value(bug.security_rating()).unwrap();
    val["security_class"] = serde_json::to_value(bug.security_class()).unwrap();
    val["cvss_vector"] = serde_json::to_value(bug.cvss_vector()).unwrap();
    val["security_summary"] = serde_json::to_value(bug.security_summary()).unwrap();
    val["security_eval_requested"] = serde_json::Value::Bool(bug.security_eval_requested());
    if include_full_evaluation {
        val["security_evaluation"] = serde_json::to_value(bug.security_evaluation()).unwrap();
    }
}

async fn get_bug(
    OptionalPrincipal(principal): OptionalPrincipal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = resolve_bug_read_principal(principal, &query)?;
    let (bug, access) = readable_bug_for_view(&state, &principal, &query).await?;
    let mut val = serde_json::to_value(&bug).unwrap_or(serde_json::json!({}));
    val["slug"] = serde_json::Value::String(bug.bugid.clone());
    val["problem"] = serde_json::Value::String(bug.problem().to_string());
    val["severity"] = serde_json::to_value(bug.severity()).unwrap();
    val["severity_explanation"] = serde_json::to_value(bug.severity_explanation()).unwrap();
    val["description"] = serde_json::to_value(bug.description()).unwrap();
    val["inline_review"] = serde_json::Value::String(bug.inline_review());
    val["locations"] = serde_json::to_value(bug.locations()).unwrap();
    val["source_files"] = serde_json::to_value(bug.source_files()).unwrap();
    val["introduced_in_commit"] = serde_json::to_value(bug.introduced_in_commit()).unwrap();
    val["verified_on_sha"] = serde_json::to_value(bug.verified_on_sha()).unwrap();
    val["is_fixed"] = serde_json::Value::Bool(bug.is_fixed());
    val["fixed_in_commit"] = serde_json::to_value(bug.fixed_in_commit()).unwrap();
    val["raw_input"] = serde_json::to_value(bug.raw_input()).unwrap();
    val["tokens_in"] = serde_json::Value::Number(bug.tokens_in().into());
    val["tokens_out"] = serde_json::Value::Number(bug.tokens_out().into());
    val["tokens_cached"] = serde_json::Value::Number(bug.tokens_cached().into());
    attach_security_fields(&bug, &mut val, true);

    attach_duplicate_relations(&state, &principal, &bug, &mut val).await?;
    val["can_comment"] = serde_json::Value::Bool(!state.read_only && access.can_comment());
    val["can_manage"] = serde_json::Value::Bool(!state.read_only && access.can_manage());
    let evidence = load_redacted_bug_evidence(&state, &principal, bug.id).await?;
    let (has_reproducer, has_proposed_fix) = attachment_flags_from_evidence(&evidence);
    val["has_reproducer"] = serde_json::Value::Bool(has_reproducer);
    val["has_proposed_fix"] = serde_json::Value::Bool(has_proposed_fix);
    val["evidence"] = evidence;
    if let Some(obj) = val.as_object_mut() {
        for key in [
            "raw_input",
            "vector_json",
            "enrichments",
            "tokens_in",
            "tokens_out",
            "tokens_cached",
        ] {
            obj.remove(key);
        }
    }
    Ok(Json(val))
}

/// Reproducer-like enrichment kinds gated behind authenticated access.
fn is_reproducer_enrichment_kind(kind: &str) -> bool {
    matches!(kind, "reproducer" | "testcase" | "poc")
}

/// Proposed-fix enrichment kinds surfaced as unmerged patch attachments.
///
/// Merged upstream commits recorded by `fix_check` (`fix_candidate`) are
/// deliberately excluded because they represent landed fixes already shown via
/// `fixed_in_commit` and `Fixed` status rather than proposed patches.
fn is_proposed_fix_enrichment_kind(kind: &str) -> bool {
    matches!(kind, "proposed_fix" | "suggested_fix")
}

#[derive(Debug, Clone, Copy, Default)]
struct BugAttachmentFlags {
    has_reproducer: bool,
    has_proposed_fix: bool,
}

fn attachment_flags_from_evidence(evidence: &serde_json::Value) -> (bool, bool) {
    let Some(activity) = evidence.get("activity").and_then(|a| a.as_array()) else {
        return (false, false);
    };
    let mut has_reproducer = false;
    let mut has_proposed_fix = false;
    for item in activity {
        if let Some(kind) = item.get("kind").and_then(|k| k.as_str()) {
            if is_reproducer_enrichment_kind(kind) {
                has_reproducer = true;
            } else if is_proposed_fix_enrichment_kind(kind) {
                has_proposed_fix = true;
            }
        }
    }
    (has_reproducer, has_proposed_fix)
}

async fn resolve_bug_attachment_flags(
    state: &AppState,
    principal: &Principal,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, BugAttachmentFlags>, StatusCode> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let candidates = state
        .db
        .bug_family_attachment_candidates(ids)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let readable_foreign = if principal.has_global_bug_visibility() {
        None
    } else {
        let mut foreign_ids: Vec<i64> = candidates
            .iter()
            .filter_map(|&(root_id, member_id, _)| (member_id != root_id).then_some(member_id))
            .collect();
        foreign_ids.sort_unstable();
        foreign_ids.dedup();
        if foreign_ids.is_empty() {
            Some(std::collections::HashSet::new())
        } else {
            Some(readable_bug_ids(state, principal, &foreign_ids).await?)
        }
    };

    let allow_reproducers = principal.is_authenticated();
    let mut flags_by_bug = std::collections::HashMap::new();
    for (root_id, member_id, kind) in candidates {
        if member_id != root_id
            && let Some(ref readable) = readable_foreign
            && !readable.contains(&member_id)
        {
            continue;
        }
        let entry: &mut BugAttachmentFlags = flags_by_bug.entry(root_id).or_default();
        if allow_reproducers && is_reproducer_enrichment_kind(&kind) {
            entry.has_reproducer = true;
        } else if is_proposed_fix_enrichment_kind(&kind) {
            entry.has_proposed_fix = true;
        }
    }
    Ok(flags_by_bug)
}

/// Loads a bug's deduplicated family evidence with interaction logs omitted and
/// inaccessible duplicate counterparts redacted.
async fn load_redacted_bug_evidence(
    state: &AppState,
    principal: &Principal,
    bug_id: i64,
) -> Result<serde_json::Value, StatusCode> {
    let mut family = state
        .db
        .bug_family(bug_id, false)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut check_ids: Vec<i64> = family.iter().map(|member| member.id).collect();
    for member in &family {
        check_ids.extend(referenced_duplicate_ids(member));
    }
    check_ids.sort_unstable();
    check_ids.dedup();
    let readable_by_principal = readable_bug_ids(state, principal, &check_ids).await?;
    let mut readable_family = readable_by_principal.clone();
    readable_family.insert(bug_id);
    family.retain(|member| readable_family.contains(&member.id));
    for member in &mut family {
        redact_inaccessible_duplicate_enrichments(member, &readable_by_principal);
    }
    let mut evidence = state
        .db
        .bug_evidence(&family)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let hide_candidates = !principal.has_global_bug_visibility();
    let hide_reproducers = !principal.is_authenticated();
    if (hide_candidates || hide_reproducers)
        && let Some(activity) = evidence.get_mut("activity").and_then(|a| a.as_array_mut())
    {
        activity.retain(|e| {
            let Some(kind) = e.get("kind").and_then(|k| k.as_str()) else {
                return true;
            };
            if hide_candidates && matches!(kind, "candidate" | "raw_candidate") {
                return false;
            }
            if hide_reproducers && is_reproducer_enrichment_kind(kind) {
                return false;
            }
            true
        });
    }
    Ok(evidence)
}

/// Resolves the canonical target of a duplicate bug when the caller has read
/// authority over that canonical counterpart.
async fn readable_canonical_target(
    state: &AppState,
    principal: &Principal,
    bug: &crate::db::Bug,
) -> Result<Option<(i64, crate::bug_markdown::CanonicalDuplicate)>, StatusCode> {
    if bug.lifecycle_status != crate::db::BugLifecycleStatus::Duplicate {
        return Ok(None);
    }
    let Some(canonical_id) = bug.duplicate_of_id else {
        return Ok(None);
    };
    let Some(canonical) = state.db.get_bug(canonical_id).await.ok().flatten() else {
        return Ok(None);
    };
    if !bug_access(
        state,
        principal,
        canonical.id,
        canonical.assignee.as_deref(),
    )
    .await?
    .can_read()
    {
        return Ok(None);
    }
    Ok(Some((
        canonical.id,
        crate::bug_markdown::CanonicalDuplicate {
            bugid: canonical.bugid.clone(),
            problem: canonical.problem().to_string(),
        },
    )))
}

/// Attaches the bug's duplicate relations, omitting any counterpart the caller
/// may not read. A pointer to an invisible bug would disclose both that it
/// exists and what it is about.
async fn attach_duplicate_relations(
    state: &AppState,
    principal: &Principal,
    bug: &crate::db::Bug,
    val: &mut serde_json::Value,
) -> Result<(), StatusCode> {
    if bug.lifecycle_status == crate::db::BugLifecycleStatus::Duplicate {
        match readable_canonical_target(state, principal, bug).await? {
            Some((canonical_id, canon)) => {
                val["duplicate_of"] = serde_json::json!({
                    "id": canonical_id,
                    "bugid": canon.bugid,
                    "problem": canon.problem,
                });
            }
            None => {
                if let Some(obj) = val.as_object_mut() {
                    obj.remove("duplicate_of_id");
                }
            }
        }
        return Ok(());
    }

    let Ok(duplicates) = state.db.list_duplicates_for_bug(bug.id).await else {
        return Ok(());
    };
    let ids: Vec<i64> = duplicates.iter().map(|d| d.id).collect();
    let readable = readable_bug_ids(state, principal, &ids).await?;
    let summaries: Vec<serde_json::Value> = duplicates
        .iter()
        .filter(|d| readable.contains(&d.id))
        .map(|d| {
            serde_json::json!({
                "id": d.id,
                "bugid": d.bugid,
                "problem": d.problem(),
                "created_at": d.created_at,
            })
        })
        .collect();
    val["duplicates"] = serde_json::Value::Array(summaries);
    Ok(())
}

async fn get_bug_raw(
    principal: Principal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let bug = transcript_bug(&state, &principal, &query).await?;
    let records = state
        .db
        .bug_family(bug.id, true)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        serde_json::json!({ "bugid": bug.bugid, "records": records }),
    ))
}

/// Serves the payload the bug workflow was started with for a single bug.
/// Duplicates keep their own candidate records, so each one resolves to the
/// input that produced it rather than the canonical bug's input.
async fn get_bug_input(
    principal: Principal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let bug = transcript_bug(&state, &principal, &query).await?;

    let inputs: Vec<serde_json::Value> = bug
        .enrichments
        .iter()
        .filter(|e| e.kind == "candidate" || e.kind == "raw_candidate")
        .map(|e| {
            serde_json::json!({
                "enrichment_id": e.id,
                "created_at": e.created_at,
                "author": e.author,
                "tool": e.tool,
                "model": e.model,
                "input": e.data_json,
                "content": e.content,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "bugid": bug.bugid,
        "title": bug.title,
        "inputs": inputs,
    })))
}

async fn get_bug_enrichments(
    principal: Principal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let mut bug = readable_bug(&state, &principal, &query).await?;
    if !principal.has_global_bug_visibility() {
        bug.enrichments
            .retain(|e| e.kind != "candidate" && e.kind != "raw_candidate");
    }
    if !principal.is_authenticated() {
        bug.enrichments
            .retain(|e| !is_reproducer_enrichment_kind(&e.kind));
    }
    let refs = referenced_duplicate_ids(&bug);
    let readable_refs = readable_bug_ids(&state, &principal, &refs).await?;
    redact_inaccessible_duplicate_enrichments(&mut bug, &readable_refs);
    Ok(Json(
        serde_json::to_value(&bug.enrichments).unwrap_or_default(),
    ))
}

async fn get_bug_logs(
    principal: Principal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let bug = transcript_bug(&state, &principal, &query).await?;
    let result = state.db.get_bug_logs(bug.id).await;

    match result {
        Ok(Some(logs_str)) => {
            let parsed: serde_json::Value =
                serde_json::from_str(&logs_str).unwrap_or(serde_json::Value::String(logs_str));
            Ok(Json(parsed))
        }
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(e) => {
            tracing::error!("Database error fetching bug logs: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn analyze_bug(
    principal: Principal,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Result<Json<BugOutcome>, axum::response::Response> {
    if state.read_only {
        return Err((
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.".to_string(),
        )
            .into_response());
    }

    // Filing a bug runs an LLM analysis, so it costs money and is granted
    // explicitly rather than falling out of any read or review capability.
    if !principal.may_create() {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't have permissions to file bugs.".to_string(),
        )
            .into_response());
    }

    if !state.settings.linux_bug.enabled {
        return Err((
            StatusCode::NOT_FOUND,
            "Linux bug tracking is disabled on this server.".to_string(),
        )
            .into_response());
    }

    use axum::extract::FromRequest;
    let Json(payload) = Json::<AnalyzeBugPayload>::from_request(request, &state)
        .await
        .map_err(IntoResponse::into_response)?;

    // Uncached, as this asked for before the cached constructor grew to take the
    // AI settings and a database path: filing a bug is a one-off analysis.
    let provider = match crate::ai::create_provider(&state.settings) {
        Ok(p) => p,
        Err(e) => {
            // The reason names the provider and its configuration, so it stays
            // in the log rather than going back over the wire.
            tracing::error!("Failed to create AI provider: {}", e);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Analysis is unavailable.".to_string(),
            )
                .into_response());
        }
    };

    let project = state.settings.project.kind.unwrap_or_default();
    let repo_path = std::path::PathBuf::from(&state.settings.git.repository_path);
    let tools = if repo_path.exists() {
        let mut mainline_sha = None;
        for ref_name in ["origin/master", "origin/main", "master", "main", "HEAD"] {
            if let Ok(sha) = crate::git_ops::get_commit_hash(&repo_path, ref_name).await {
                mainline_sha = Some(sha);
                break;
            }
        }
        let mut tb = crate::toolbox::ToolBox::new(repo_path);
        if let Some(m_sha) = mainline_sha {
            tb.set_virtual_head(m_sha);
        }
        Some(std::sync::Arc::new(tb))
    } else {
        None
    };

    let source_tool = payload
        .tool
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "api".into());
    let source_model = payload
        .model
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(provider.get_capabilities().model_name));
    let mut payload = payload.input;
    if payload.subsystems.is_empty() && !payload.source_files.is_empty() {
        let mindex = crate::maintainers::get_global_maintainers().unwrap_or_else(|| {
            crate::maintainers::MaintainersIndex::load_for_project(
                project,
                std::path::Path::new(&state.settings.git.repository_path),
            )
        });
        if project.uses_maintainers() {
            payload.subsystems = if mindex.is_ready_for_reconcile() {
                mindex.attribute_files(&payload.source_files)
            } else {
                Vec::new()
            };
        } else {
            let mut subs: Vec<_> =
                crate::workflows::linux_bug::extract_directory_subsystems_for_project(
                    &payload.source_files,
                    project,
                )
                .into_iter()
                .map(crate::db::AttributedSubsystem::from_path_prefix)
                .collect();
            subs.extend(
                mindex
                    .bugs_access_sections(&payload.source_files)
                    .into_iter()
                    .map(crate::db::AttributedSubsystem::from_upstream_grant),
            );
            payload.subsystems = subs;
        }
    }

    let actor = if principal.email().is_empty() {
        format!("authorized client ({})", addr.ip())
    } else {
        principal.email().to_string()
    };
    let attributed_db = state.db.with_bug_actor(&actor, &source_tool, source_model);
    match crate::workflows::linux_bug::process_issue_for_project(
        provider.as_ref(),
        tools,
        &attributed_db,
        payload,
        Some("api_analyze"),
        project,
    )
    .await
    {
        Ok(outcome) => Ok(Json(outcome)),
        Err(e) => {
            // The failure quotes paths, prompts and provider responses, none of
            // which belong in a response body.
            tracing::error!("Pre-existing bug analysis failed: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Analysis failed.".to_string(),
            )
                .into_response())
        }
    }
}

async fn render_bug_markdown_response(
    principal: Principal,
    state: &AppState,
    headers: &axum::http::HeaderMap,
    query: &BugQuery,
) -> Result<axum::response::Response, StatusCode> {
    let principal = resolve_bug_read_principal(principal, query)?;
    let (bug, _) = readable_bug_for_view(state, &principal, query).await?;
    let canonical = readable_canonical_target(state, &principal, &bug)
        .await?
        .map(|(_, canon)| canon);
    let evidence = load_redacted_bug_evidence(state, &principal, bug.id).await?;
    let activity = evidence
        .get("activity")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let base_url = crate::bug_markdown::resolve_public_base_url(&state.settings, headers);
    let reported_by = crate::bug_markdown::resolve_reported_by(&state.settings, &bug.reporter);
    let project = crate::bug_markdown::target_project_for_bug(&state.settings, &bug.bugid);

    let body = crate::bug_markdown::render_bug_markdown(&crate::bug_markdown::BugMarkdownContext {
        bug: &bug,
        base_url: &base_url,
        reported_by: &reported_by,
        project,
        canonical_duplicate: canonical.as_ref(),
        activity,
    });

    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            ),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response())
}

async fn get_bug_markdown(
    OptionalPrincipal(principal): OptionalPrincipal,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<BugQuery>,
) -> Result<axum::response::Response, StatusCode> {
    render_bug_markdown_response(principal, &state, &headers, &query).await
}

fn is_valid_bugid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 128
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn bug_path_handler(
    OptionalPrincipal(principal): OptionalPrincipal,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(bugid): Path<String>,
) -> Result<axum::response::Response, StatusCode> {
    if let Some(stem) = bugid.strip_suffix(".md") {
        if !is_valid_bugid_slug(stem) {
            return Err(StatusCode::NOT_FOUND);
        }
        let query = BugQuery {
            id: None,
            bugid: Some(stem.to_string()),
            slug: None,
        };
        return render_bug_markdown_response(principal, &state, &headers, &query).await;
    }
    if !is_valid_bugid_slug(&bugid) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Redirect::temporary(&format!("/#/bug/{}", bugid)).into_response())
}

async fn get_message(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PatchQuery>,
) -> Result<Json<crate::db::MessageRow>, StatusCode> {
    let result = if let Ok(id_val) = query.id.parse::<i64>() {
        debug!("Fetching details for message id: {}", id_val);
        state.db.get_message_details(id_val).await
    } else {
        debug!("Fetching details for message msgid: {}", query.id);
        state.db.get_message_details_by_msgid(&query.id).await
    };

    match result {
        Ok(Some(mut details)) => {
            if (details.body.is_none() || details.body.as_deref() == Some(""))
                && let (Some(hash), Some(group)) = (&details.git_blob_hash, &details.mailing_list)
            {
                let repo_root = std::path::PathBuf::from("archives").join(group);

                // 1. Find all potential repo paths (root + epochs)
                let mut candidate_paths = Vec::new();

                // Check epochs first (most likely for recent messages)
                if let Ok(mut entries) = tokio::fs::read_dir(&repo_root).await {
                    let mut epochs = Vec::new();
                    while let Ok(Some(entry)) = entries.next_entry().await {
                        if let Ok(ft) = entry.file_type().await
                            && ft.is_dir()
                            && let Ok(name) = entry.file_name().into_string()
                            && let Ok(num) = name.parse::<i32>()
                        {
                            epochs.push(num);
                        }
                    }
                    epochs.sort_by(|a, b| b.cmp(a)); // Descending

                    for epoch in epochs {
                        candidate_paths.push(repo_root.join(epoch.to_string()));
                    }
                }

                // Add root as fallback
                candidate_paths.push(repo_root.clone());

                // 2. Search for blob
                for path in candidate_paths {
                    if let Ok(raw) = crate::git_ops::read_blob(&path, hash).await
                        && let Ok((metadata, _)) = crate::patch::parse_email(&raw)
                    {
                        details.body = Some(metadata.body);
                        break;
                    }
                }
            }
            Ok(Json(details))
        }
        Ok(None) => {
            debug!("Message not found: {}", query.id);
            Err(StatusCode::NOT_FOUND)
        }
        Err(e) => {
            error!("Database error: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn get_stats(
    State(_state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let pending = crate::metrics::get_pending_patches();
    let reviewing = crate::metrics::get_reviewing_patches();
    let messages = crate::metrics::get_messages();
    let patchsets = crate::metrics::get_patchsets();
    let repo_packs = crate::metrics::get_repo_packs();
    let repo_pack_bytes = crate::metrics::get_repo_pack_bytes();
    let reviews_skipped_unchanged = crate::metrics::get_reviews_skipped_unchanged();

    Ok(Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "pending": pending,
        "reviewing": reviewing,
        "messages": messages,
        "patchsets": patchsets,
        "repo_packs": repo_packs,
        "repo_pack_bytes": repo_pack_bytes,
        "reviews_skipped_unchanged": reviews_skipped_unchanged
    })))
}

async fn stats_timeline(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SubsystemQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let data = state
        .stats_timeline_cache
        .get_or_fetch(params.subsystem_id, || async {
            state
                .db
                .get_timeline_stats(params.subsystem_id)
                .await
                .map_err(|e| {
                    error!("Error getting timeline stats: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })
        })
        .await?;
    Ok(Json(data))
}

async fn stats_reviews(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let data = state
        .stats_reviews_cache
        .get_or_fetch(|| async {
            state.db.get_review_stats().await.map_err(|e| {
                error!("Error getting review stats: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })
        })
        .await?;
    Ok(Json(data))
}

async fn stats_tools(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let data = state
        .stats_tools_cache
        .get_or_fetch(|| async {
            state.db.get_tool_usage_stats().await.map_err(|e| {
                error!("Error getting tool stats: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })
        })
        .await?;
    Ok(Json(data))
}

async fn rerun_patchset(
    auth: crate::auth::OptionalAuthUser,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<PatchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if state.read_only {
        return Err((
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.".into(),
        ));
    }

    if !is_authorized(
        &state,
        &headers,
        auth.0.as_ref(),
        crate::settings::Permission::Review,
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't have permissions to rerun patchsets.".into(),
        ));
    }

    let id = query
        .id
        .parse::<i64>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid id parameter".into()))?;

    state.db.rerun_patchset(id).await.map_err(|e| {
        error!("Failed to rerun patchset {}: {}", id, e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to rerun patchset".into(),
        )
    })?;

    Ok(Json(serde_json::json!({ "status": "accepted" })))
}

async fn release_patchset_embargo(
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): OptionalPrincipal,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<PatchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if state.read_only {
        return Err((
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.".into(),
        ));
    }

    let id = query
        .id
        .parse::<i64>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid id parameter".into()))?;

    let allowed = can_release_patchset_embargo(&state, &headers, auth.0.as_ref(), &principal, id)
        .await
        .map_err(|status| {
            (
                status,
                "Failed to verify permissions to release embargo.".into(),
            )
        })?;
    if !allowed {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't have permissions to release the embargo on this patchset.".into(),
        ));
    }

    let now = chrono::Utc::now().timestamp();
    let released = state
        .db
        .release_patchset_embargo(id, now)
        .await
        .map_err(|e| {
            error!("Failed to release embargo on patchset {}: {}", id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to release embargo".into(),
            )
        })?;
    if released {
        info!(
            "Released embargo on patchset {} (actor: {})",
            id,
            if principal.email().is_empty() {
                "operator/acl"
            } else {
                principal.email()
            }
        );
        state.patchsets_homepage_cache.invalidate().await;
    }

    Ok(Json(serde_json::json!({
        "status": "released",
        "released": released,
    })))
}

async fn cancel_patchset(
    auth: crate::auth::OptionalAuthUser,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<CancelQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if state.read_only {
        return Err((
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.".into(),
        ));
    }

    if !is_authorized(
        &state,
        &headers,
        auth.0.as_ref(),
        crate::settings::Permission::Cancel,
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't have permissions to cancel patchsets.".into(),
        ));
    }

    let cancelled = state
        .db
        .cancel_patchset(query.id, query.force)
        .await
        .map_err(|e| {
            error!("Failed to cancel patchset {}: {}", query.id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to cancel patchset".into(),
            )
        })?;

    if cancelled {
        info!("Patchset {} cancelled (force={})", query.id, query.force);
        Ok(Json(serde_json::json!({ "status": "cancelled" })))
    } else {
        let reason = if query.force {
            "Patchset is not in a cancellable state (must be Pending, Incomplete, or In Review)"
        } else {
            "Patchset is not in a cancellable state (must be Pending or Incomplete; use force=true for In Review)"
        };
        Ok(Json(serde_json::json!({
            "status": "not_modified",
            "reason": reason
        })))
    }
}

async fn rerun_patch(
    auth: crate::auth::OptionalAuthUser,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(query): Query<RerunPatchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if state.read_only {
        return Err((
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.".into(),
        ));
    }

    if !is_authorized(
        &state,
        &headers,
        auth.0.as_ref(),
        crate::settings::Permission::Review,
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            "You don't have permissions to rerun patches.".into(),
        ));
    }

    state
        .db
        .rerun_patch(query.patchset_id, query.patch_id)
        .await
        .map_err(|e| {
            error!(
                "Failed to rerun patch {} in patchset {}: {}",
                query.patch_id, query.patchset_id, e
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to rerun patch".into(),
            )
        })?;

    Ok(Json(serde_json::json!({ "status": "accepted" })))
}

const EMAIL_WORKER_STALE_SECONDS: i64 = 300;

async fn health_check(State(state): State<Arc<AppState>>) -> StatusCode {
    if let Some(hb) = &state.email_worker_heartbeat {
        let last = hb.load(std::sync::atomic::Ordering::Relaxed);
        let now = chrono::Utc::now().timestamp();
        if last > 0 && now.saturating_sub(last) > EMAIL_WORKER_STALE_SECONDS {
            error!(
                "Health check failed: EmailWorker heartbeat is stale ({}s old)",
                now.saturating_sub(last)
            );
            return StatusCode::SERVICE_UNAVAILABLE;
        }
    }
    StatusCode::OK
}

async fn get_config(
    auth: crate::auth::OptionalAuthUser,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let is_auth = |perm| is_authorized(&state, &headers, auth.0.as_ref(), perm);
    let can_review = !state.read_only && is_auth(crate::settings::Permission::Review);
    let can_cancel = !state.read_only && is_auth(crate::settings::Permission::Cancel);
    let can_ingest = !state.read_only && is_auth(crate::settings::Permission::Ingest);

    let project = state.settings.project.kind.unwrap_or_default();

    Ok(Json(serde_json::json!({
        "project_name": state.settings.project.name,
        "project": project.display_name(),
        "project_description": state.settings.project.description,
        "project_domain": state.settings.project.domain,
        "attribution": state.settings.project.attribution(),
        "forge_enabled": state.settings.forge.enabled,
        "bugs_enabled": state.settings.linux_bug.enabled,
        "bug_fix_check_enabled": state.settings.linux_bug.fix_check_enabled,
        "read_only": state.read_only,
        "analytics_id": state.settings.server.analytics_id,
        "permissions": {
            "review": can_review,
            "cancel": can_cancel,
            "ingest": can_ingest,
        },
        "user": {
            "email": auth.0.as_ref().map(|u| &u.email),
            "is_authenticated": auth.0.is_some(),
        },
        "version": env!("CARGO_PKG_VERSION"),
        "git_hash": env!("GIT_HASH"),
    })))
}

async fn forge_webhook(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<Arc<AppState>>,
    Path(provider): Path<String>,
    headers: axum::http::HeaderMap,
    request: axum::extract::Request,
) -> Result<Json<serde_json::Value>, axum::response::Response> {
    if state.read_only {
        return Err(StatusCode::FORBIDDEN.into_response());
    }

    let webhook_secret = state.settings.forge.webhook_secret.as_deref();
    let has_secret = webhook_secret.is_some();

    // Access control: when webhook_secret is configured, signature
    // verification in validate_event is the sole access control for ALL
    // requests. This is critical for reverse proxy deployments where all
    // traffic arrives from loopback — the signature check cannot be
    // bypassed by source IP.
    //
    // Without a secret there is nothing to verify, so the only callers left
    // are ones that can prove they share this machine by presenting the local
    // token, plus the explicit --enable-unsafe-all-submit flag. A forge cannot
    // do either, which is the point: an endpoint a forge can reach
    // unauthenticated is an endpoint anyone can reach, and arriving on
    // loopback never distinguished the two behind a reverse proxy.
    if !has_secret && !presents_local_token(&headers, &state) && !state.allow_all_submit {
        warn!(
            "Refused {} webhook from {}: configure webhook_secret or use --enable-unsafe-all-submit",
            crate::forge::loggable(&provider),
            addr
        );
        return Err(StatusCode::FORBIDDEN.into_response());
    }

    let forge = state.forge_registry.get(&provider).ok_or_else(|| {
        warn!(
            "Unknown forge provider: {}",
            crate::forge::loggable(&provider)
        );
        StatusCode::NOT_FOUND.into_response()
    })?;

    use axum::extract::FromRequest;
    let body = axum::body::Bytes::from_request(request, &state)
        .await
        .map_err(IntoResponse::into_response)?;

    // A rejected delivery is reported by the forge as a bare status code, so
    // the log line is the only place an administrator can learn which event
    // was refused and why.
    let event = forge
        .validate_event(&headers, &body, webhook_secret)
        .inspect_err(|status| {
            warn!(
                "Rejected {} webhook event {} from {}: {}",
                forge.name(),
                crate::forge::event_label(&headers),
                addr,
                status
            );
        })
        .map_err(IntoResponse::into_response)?;

    if event == crate::forge::ForgeEvent::Handshake {
        info!(
            "{} webhook handshake from {} acknowledged",
            forge.name(),
            addr
        );
        return Ok(Json(serde_json::json!({
            "status": "ok",
            "message": format!("{} webhook endpoint is configured", forge.name())
        })));
    }

    let (action, metadata) = forge
        .parse_payload(&body)
        .inspect_err(|status| {
            warn!(
                "Rejected {} webhook payload from {}: {} ({} bytes)",
                forge.name(),
                addr,
                status,
                body.len()
            );
        })
        .map_err(IntoResponse::into_response)?;

    info!(
        "{} {}: {} - {}",
        forge.name(),
        crate::forge::loggable(&action),
        metadata.pr_title.as_deref().unwrap_or("(no title)"),
        metadata.pr_url.as_deref().unwrap_or("(no url)")
    );

    // A forge reports far more than new commits, and the base sha it sends
    // moves with the target branch. Reviewing an action that changed only a
    // label would spend a full review re-reading code that did not change.
    if forge.review_intent(&action) == crate::forge::ReviewIntent::Skip {
        debug!(
            "{} {} carries no new commits, skipping review",
            forge.name(),
            crate::forge::loggable(&action)
        );
        return Ok(Json(serde_json::json!({
            "status": "ignored",
            "message": format!("{} action carries no new commits", forge.name())
        })));
    }

    if let Some(ref author) = metadata.author
        && crate::forge::is_dependabot_author(author)
    {
        debug!(
            "{} PR #{} by {} is from Dependabot, skipping review",
            forge.name(),
            metadata.pr_number,
            crate::forge::loggable(author)
        );
        return Ok(Json(serde_json::json!({
            "status": "ignored",
            "message": "Dependabot pull requests are not reviewed"
        })));
    }

    if crate::fetcher::url_has_embedded_credentials(metadata.repo_url.as_deref()) {
        warn!(
            "Rejected {} PR #{} webhook with credentialed repository URL",
            forge.name(),
            metadata.pr_number
        );
        return Err(StatusCode::BAD_REQUEST.into_response());
    }

    // The request URL survives the fetch queue. It must not identify a
    // different provider than the one that authenticated this delivery.
    if let Some(url) = metadata.pr_url.as_deref()
        && state
            .forge_registry
            .request_target(url, metadata.pr_number)
            .is_none_or(|(target, _)| target != provider)
    {
        warn!(
            "Rejected webhook: request URL does not identify {} request #{}",
            forge.name(),
            metadata.pr_number
        );
        return Err(StatusCode::BAD_REQUEST.into_response());
    }

    ingest_forge_pull_request(&state.db, &state.fetch_sender, forge.name(), metadata)
        .await
        .map_err(|e| {
            error!("{}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?;

    Ok(Json(serde_json::json!({
        "status": "accepted",
        "message": format!("{} {} queued for review", forge.name(), action)
    })))
}

/// Persist a forge pull/merge request placeholder and enqueue its git fetch in
/// `fetch_queue`. Returns `Ok(true)` when a fetch was queued, or `Ok(false)`
/// when skipped (Dependabot author or revision already in an active/completed
/// review state).
pub async fn ingest_forge_pull_request(
    db: &Database,
    fetch_sender: &mpsc::Sender<FetchRequest>,
    forge_name: &str,
    metadata: crate::forge::ForgeMetadata,
) -> Result<bool, String> {
    if let Some(ref author) = metadata.author
        && crate::forge::is_dependabot_author(author)
    {
        debug!(
            "{} PR #{} by {} is from Dependabot, skipping review",
            forge_name,
            metadata.pr_number,
            crate::forge::loggable(author)
        );
        return Ok(false);
    }

    if crate::fetcher::url_has_embedded_credentials(metadata.repo_url.as_deref()) {
        return Err(format!(
            "Rejected {} PR #{} with credentialed repository URL",
            forge_name, metadata.pr_number
        ));
    }

    let default_subject = format!("{} #{}", forge_name, metadata.pr_number);
    let subject = metadata.pr_title.as_deref().unwrap_or(&default_subject);

    let commit_range = format!("{}..{}", metadata.base_sha, metadata.head_sha);
    let placeholder_id = format!("mr-{}-{}@sashiko.local", metadata.pr_number, commit_range);

    let slug = metadata.repo_url.as_ref().map(|url| {
        let repo = crate::forge::extract_repo_name_from_url(url);
        format!("{}-{}", repo, metadata.pr_number)
    });

    let ps_id = db
        .create_fetching_patchset(
            &placeholder_id,
            &format!("Fetching {} PR/MR: {}", forge_name, subject),
            None,
            None,
            metadata.pr_url.as_deref(),
            Some(subject),
            Some(metadata.pr_number),
            slug.as_deref(),
        )
        .await
        .map_err(|e| format!("Failed to create placeholder patchset: {}", e))?;

    let should_enqueue = match db.get_patchset_status(ps_id).await {
        Ok(Some(status)) => status == "Fetching",
        Ok(None) => false,
        Err(e) => {
            fail_fetching_patchset_logged(
                db,
                &placeholder_id,
                "Failed to verify placeholder patchset status",
            )
            .await;
            return Err(format!(
                "Failed to inspect placeholder patchset status: {}",
                e
            ));
        }
    };

    if !should_enqueue {
        return Ok(false);
    }

    if let Err(e) = db
        .enqueue_fetch_request(
            metadata.repo_url.as_deref(),
            &commit_range,
            metadata.pr_url.as_deref(),
            metadata.pr_title.as_deref(),
            Some(metadata.pr_number),
        )
        .await
    {
        fail_fetching_patchset_logged(db, &placeholder_id, "Failed to enqueue fetch request").await;
        return Err(format!(
            "Failed to persist fetch request in fetch_queue: {}",
            e
        ));
    }

    let req = FetchRequest {
        repo_url: metadata.repo_url,
        commit_hash: commit_range,
        mr_url: metadata.pr_url,
        mr_title: metadata.pr_title,
        mr_number: Some(metadata.pr_number),
    };
    let _ = fetch_sender.try_send(req);

    Ok(true)
}

async fn list_bugs(
    principal: Principal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugListQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let scope = principal.readable_section_names();
    let page = query.page.unwrap_or(1).max(1);
    let per_page = query.per_page.unwrap_or(50).clamp(1, 100);

    let min_sev = query
        .min_severity
        .as_deref()
        .or(query.severity.as_deref())
        .map(crate::db::Severity::from_str);

    let parsed_subsystems: Option<Vec<String>> = if let Some(ref subs_str) = query.subsystems {
        let subs: Vec<String> = if subs_str.trim().starts_with('[') {
            serde_json::from_str(subs_str).unwrap_or_else(|_| {
                subs_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
        } else {
            subs_str
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        Some(subs)
    } else if let Some(ref sub_str) = query.subsystem
        && sub_str.contains(',')
    {
        let subs: Vec<String> = sub_str
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Some(subs)
    } else {
        None
    };

    // Unknown filter values are rejected outright: silently returning an empty
    // list would look identical to "no bugs match" and hide the typo.
    let lifecycle_status = match query.lifecycle_status.as_deref().map(str::parse) {
        Some(Ok(status)) => Some(status),
        Some(Err(_)) => return Err(StatusCode::BAD_REQUEST),
        None => None,
    };
    let pipeline_state = match query.pipeline_state.as_deref().map(str::parse) {
        Some(Ok(state)) => Some(state),
        Some(Err(_)) => return Err(StatusCode::BAD_REQUEST),
        None => None,
    };
    let min_security_score_tenths = match query
        .min_security_score
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match crate::security_eval::parse_security_score_tenths(raw) {
            Ok(tenths) => Some(tenths),
            Err(_) => return Err(StatusCode::BAD_REQUEST),
        },
        None => None,
    };
    let parsed_security_classes: Option<Vec<crate::security_eval::SecurityClass>> = match query
        .security_class
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let mut classes = Vec::new();
            for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match part.parse::<crate::security_eval::SecurityClass>() {
                    Ok(cls) => classes.push(cls),
                    Err(_) => return Err(StatusCode::BAD_REQUEST),
                }
            }
            if classes.is_empty() {
                None
            } else {
                Some(classes)
            }
        }
        None => None,
    };
    let assignee = match query
        .assignee
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(who) if who.eq_ignore_ascii_case("none") => {
            Some(crate::db::AssigneeFilter::Unassigned)
        }
        Some(who) if who.eq_ignore_ascii_case("me") => {
            let me = principal.email().trim();
            if me.is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            Some(crate::db::AssigneeFilter::Is(me))
        }
        Some(who) => Some(crate::db::AssigneeFilter::Is(who)),
        None => None,
    };

    match state
        .db
        .list_bugs(crate::db::ListBugsParams {
            page: Some(page as u32),
            limit: Some(per_page as u32),
            min_severity: min_sev,
            min_security_score_tenths,
            security_classes: parsed_security_classes.as_deref(),
            subsystem: if parsed_subsystems.is_none() {
                query.subsystem.as_deref()
            } else {
                None
            },
            subsystems: parsed_subsystems.as_deref(),
            lifecycle_status,
            pipeline_state,
            assignee,
            search: query.q.as_deref(),
            sort_by: query.sort_by.as_deref(),
            sort_order: query.sort_order.as_deref(),
            visibility: principal.visibility(&scope),
        })
        .await
    {
        Ok((items, total)) => {
            let ids: Vec<_> = items.iter().map(|b| b.id).collect();
            let mut summaries = state
                .db
                .bug_discovery_summaries(&ids)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let attachment_flags = resolve_bug_attachment_flags(&state, &principal, &ids).await?;
            let mut serialized_items = Vec::new();
            for bug in &items {
                let mut val = serde_json::to_value(bug).unwrap_or(serde_json::json!({}));
                let flags = attachment_flags.get(&bug.id).copied().unwrap_or_default();
                val["slug"] = serde_json::Value::String(bug.bugid.clone());
                val["problem"] = serde_json::Value::String(bug.problem().to_string());
                val["severity"] = serde_json::to_value(bug.severity()).unwrap();
                val["severity_explanation"] =
                    serde_json::to_value(bug.severity_explanation()).unwrap();
                val["description"] = serde_json::to_value(bug.description()).unwrap();
                val["inline_review"] = serde_json::Value::String(bug.inline_review());
                val["locations"] = serde_json::to_value(bug.locations()).unwrap();
                val["source_files"] = serde_json::to_value(bug.source_files()).unwrap();
                val["introduced_in_commit"] =
                    serde_json::to_value(bug.introduced_in_commit()).unwrap();
                val["verified_on_sha"] = serde_json::to_value(bug.verified_on_sha()).unwrap();
                val["is_fixed"] = serde_json::Value::Bool(bug.is_fixed());
                val["fixed_in_commit"] = serde_json::to_value(bug.fixed_in_commit()).unwrap();
                val["has_reproducer"] = serde_json::Value::Bool(flags.has_reproducer);
                val["has_proposed_fix"] = serde_json::Value::Bool(flags.has_proposed_fix);
                val["raw_input"] = serde_json::to_value(bug.raw_input()).unwrap();
                val["tokens_in"] = serde_json::Value::Number(bug.tokens_in().into());
                val["tokens_out"] = serde_json::Value::Number(bug.tokens_out().into());
                val["tokens_cached"] = serde_json::Value::Number(bug.tokens_cached().into());
                attach_security_fields(bug, &mut val, false);
                val.as_object_mut().map(|obj| obj.remove("enrichments"));
                val["evidence"] = summaries.remove(&bug.id).unwrap_or_else(|| serde_json::json!({"count": 0, "models": [], "tools": [], "unknown_models": 0}));
                val.as_object_mut().unwrap().remove("raw_input");
                val.as_object_mut().unwrap().remove("vector_json");
                serialized_items.push(val);
            }
            Ok(Json(serde_json::json!({
                "items": serialized_items,
                "total": total,
                "page": page,
                "per_page": per_page
            })))
        }
        Err(e) => {
            tracing::error!("Failed to fetch bugs list: {}", e);
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn list_bug_subsystems(
    principal: Principal,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BugSubsystemsQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let lifecycle_status = match query.lifecycle_status.as_deref().map(str::parse) {
        Some(Ok(status)) => status,
        Some(Err(_)) => return Err(StatusCode::BAD_REQUEST),
        None => crate::db::BugLifecycleStatus::Open,
    };
    let scope = principal.readable_section_names();
    let visibility = principal.visibility(&scope);
    // Key the cache on the parsed status so the alias and the canonical
    // spelling do not each get their own entry, and on the principal's scope so
    // that one caller's counts are never served to a caller with a different
    // reach. Every principal who reads everything shares one entry.
    let scope_key = match visibility {
        crate::db::BugVisibility::Unrestricted => "*".to_string(),
        crate::db::BugVisibility::Scoped { sections, assignee } => {
            let assignee_key = assignee.map(str::to_ascii_lowercase).unwrap_or_default();
            format!("a:{}\n{}", assignee_key, sections.join("\n"))
        }
    };
    let cache_key = Some(format!("{}|{}", lifecycle_status.as_str(), scope_key));

    let res = state
        .bug_subsystems_cache
        .get_or_fetch(cache_key, || async {
            let db = state.db.clone();
            let counts = db
                .get_subsystems_bug_counts(Some(lifecycle_status), visibility)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to fetch bug subsystem counts: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;

            let list: Vec<serde_json::Value> = counts
                .into_iter()
                .map(|(name, count)| {
                    serde_json::json!({
                        "name": name,
                        "count": count,
                        "open_bugs": count,
                    })
                })
                .collect();
            Ok::<Vec<serde_json::Value>, StatusCode>(list)
        })
        .await?;

    Ok(Json(serde_json::Value::Array(res)))
}

/// Checks that a string looks like an email address.
///
/// This deliberately stops well short of RFC validation. Its only job is to
/// catch a value that clearly is not an address, since assignees are matched
/// by exact string and a malformed one can never be filtered for.
fn is_plausible_email(value: &str) -> bool {
    match value.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !value.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

/// The authority each action demands.
///
/// Commenting is a conversation and is open to anyone who may read the bug,
/// which includes the kernel security list. Everything else rewrites the bug's
/// state and belongs to whoever maintains the affected code.
fn required_access(action: &BugAction) -> BugAccess {
    match action {
        BugAction::Comment { .. } => BugAccess::Comment,
        BugAction::Close { .. }
        | BugAction::Dismiss { .. }
        | BugAction::MarkDuplicate { .. }
        | BugAction::Assign { .. }
        | BugAction::EvaluateSecurity { .. } => BugAccess::Manage,
    }
}

/// Renders a failed bug lookup for an endpoint that answers with a message.
///
/// A bug the caller has no authority over is reported as absent, exactly as
/// the read endpoints report it, so that the two cases stay indistinguishable.
fn bug_lookup_denial(status: StatusCode) -> (StatusCode, String) {
    let message = match status {
        StatusCode::BAD_REQUEST => "Missing id or bugid param",
        StatusCode::NOT_FOUND => "Bug not found",
        StatusCode::UNAUTHORIZED => "Please log in to access bugs repository.",
        _ => "Database error",
    };
    (status, message.to_string())
}

/// Longest part of a bug title, in bytes, that an assignment notice's
/// subject carries.
const ASSIGNMENT_SUBJECT_TITLE_BYTES: usize = 80;

/// Longest part of the assigner's note, in bytes, that an assignment notice
/// carries. The whole note is on the bug page as a comment.
const ASSIGNMENT_NOTE_BYTES: usize = 4096;

/// Renders the subject and body of the notice sent to a bug's new assignee.
fn build_bug_assignment_email(
    assigner: &str,
    title: &str,
    link: &str,
    note: Option<&str>,
    base_url: &str,
) -> (String, String) {
    // Titles are model output and can span lines, which a subject cannot.
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let short_title = crate::utils::utf8_prefix(&title, ASSIGNMENT_SUBJECT_TITLE_BYTES);
    let ellipsis = if short_title.len() < title.len() {
        "..."
    } else {
        ""
    };
    let subject = format!("[sashiko] {assigner} assigned you a bug: {short_title}{ellipsis}");

    let note_block = match note.map(str::trim).filter(|n| !n.is_empty()) {
        Some(note) => {
            let shown = crate::utils::utf8_prefix(note, ASSIGNMENT_NOTE_BYTES);
            let mut indented: Vec<String> = shown
                .lines()
                .map(|line| match line.trim_end() {
                    "" => String::new(),
                    line => format!("  {line}"),
                })
                .collect();
            if shown.len() < note.len() {
                indented.push("  [...] The full note is on the bug page.".to_string());
            }
            format!("Their note:\n\n{}\n\n", indented.join("\n"))
        }
        None => String::new(),
    };
    let body = format!(
        "{assigner} assigned you this Sashiko bug report:\n\n\
         \x20 {title}\n\
         \x20 {link}\n\n\
         {note_block}\
         The link opens the report without signing in, for anyone who has it.\n\n\
         Questions about the assignment go to {assigner}, who is on Cc.\n\n\
         -- \n\
         Sashiko AI review · {base_url}"
    );
    (subject, body)
}

/// Whether `bare` (already lowercased) appears as an `L:` mailing list entry in
/// `maintainers`.
fn is_maintainers_mailing_list(
    maintainers: Option<&crate::maintainers::MaintainersIndex>,
    bare: &str,
) -> bool {
    maintainers.is_some_and(|index| {
        index.sections().iter().any(|section| {
            section
                .mailing_lists
                .iter()
                .any(|list| list.eq_ignore_ascii_case(bare))
        })
    })
}

/// Whether `address` is a deliverable individual email address — a plain
/// `lettre::Address` that is not a known or `MAINTAINERS` mailing list, not
/// Sashiko's own SMTP sender address, and not on the ACL blocklist.
///
/// Email to a list address lands in the list's public archive with a bug
/// capability link or sign-in bearer token, and an angle-bracket string that
/// fails plain `lettre::Address` parsing would mint a token for the full string
/// while SMTP delivers to the bracketed inner address.
fn is_notifiable_address(
    acl: &crate::settings::AclSettings,
    smtp: Option<&crate::settings::SmtpSettings>,
    maintainers: Option<&crate::maintainers::MaintainersIndex>,
    address: &str,
) -> bool {
    if address.parse::<lettre::Address>().is_err() {
        return false;
    }
    let bare = address.to_ascii_lowercase();
    !crate::email_router::is_known_mailing_list_bare(&bare)
        && !is_maintainers_mailing_list(maintainers, &bare)
        && smtp.is_none_or(|s| crate::email_policy::extract_bare_email(&s.sender_address) != bare)
        && !acl.is_blocklisted(address)
}

/// The notice to queue with an assignment.
struct AssignmentNotice {
    subject: String,
    body: String,
    status: &'static str,
}

/// Builds the email to a bug's new assignee, naming who assigned it, or
/// None when no notice is due. assign_bug() drops it when the assignee is
/// unchanged.
fn assignment_notice(
    state: &AppState,
    bug: &crate::db::Bug,
    assigner: &str,
    assignee: &str,
    note: Option<&str>,
) -> Option<AssignmentNotice> {
    let smtp = state.settings.smtp.as_ref()?;
    // Nobody to name, or an assignee who already knows. Addresses that
    // differ only in case name one person.
    if assigner.is_empty() || assignee.eq_ignore_ascii_case(assigner) {
        return None;
    }
    let maintainers = crate::maintainers::get_global_maintainers();
    if !is_notifiable_address(
        &state.settings.server.acl,
        Some(smtp),
        maintainers.as_deref(),
        assignee,
    ) {
        tracing::warn!(
            "Not emailing the new assignee of bug {}: {} is a list, Sashiko's own, \
             blocklisted or not a plain address",
            bug.bugid,
            assignee
        );
        return None;
    }

    let Some(base_url) = state.settings.server.mailed_link_base_url() else {
        tracing::error!(
            "Not emailing the new assignee of bug {}: server.public_base_url is \
             not a reachable URL",
            bug.bugid
        );
        return None;
    };
    let link = format!("{}/bug/{}", base_url, bug.bugid);
    let (subject, body) = build_bug_assignment_email(assigner, &bug.title, &link, note, &base_url);
    let status = if smtp.dry_run { "Dry-Run" } else { "Pending" };
    Some(AssignmentNotice {
        subject,
        body,
        status,
    })
}

async fn bug_action(
    principal: Principal,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<BugQuery>,
    axum::extract::Json(payload): axum::extract::Json<BugActionPayload>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if state.read_only {
        return Err((
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.".into(),
        ));
    }

    // The check can only run once the bug is loaded, because what the caller
    // may do depends on which subsystems the bug is attributed to and whether
    // the bug is assigned to the caller.
    let bug = readable_bug(&state, &principal, &query)
        .await
        .map_err(bug_lookup_denial)?;
    let access = bug_access(&state, &principal, bug.id, bug.assignee.as_deref())
        .await
        .map_err(bug_lookup_denial)?;
    let required = required_access(&payload.action);
    if access < required {
        return Err((
            StatusCode::FORBIDDEN,
            format!(
                "This action requires {} authority over the bug.",
                required.describe()
            ),
        ));
    }

    // Testing mode resolves an operator that proved no address, so fall back to
    // naming the peer rather than attributing the change to nobody.
    let actor = if principal.email().is_empty() {
        format!("authorized client ({})", addr.ip())
    } else {
        principal.email().to_string()
    };
    let tool = payload
        .tool
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("api");
    let model = payload.model.filter(|s| !s.trim().is_empty());
    let db = state.db.with_bug_actor(&actor, tool, model);
    match payload.action {
        BugAction::Comment { content, kind } => {
            if content.trim().is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Comment content is required".into(),
                ));
            }
            db.add_bug_enrichment(
                bug.id,
                &crate::db::NewBugEnrichment {
                    kind: kind.as_str().into(),
                    content: Some(content),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        BugAction::Close { reason } => {
            db.change_bug_status_with_reason(
                bug.id,
                crate::db::BugLifecycleStatus::Closed,
                reason.as_deref(),
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        BugAction::Dismiss { reason } => {
            db.change_bug_status_with_reason(
                bug.id,
                crate::db::BugLifecycleStatus::Dismissed,
                reason.as_deref(),
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        BugAction::MarkDuplicate {
            duplicate_of_id,
            duplicate_of_bugid,
            reasoning,
        } => {
            let target = match (duplicate_of_id, duplicate_of_bugid) {
                (Some(id), None) => db.get_bug(id).await,
                (None, Some(bugid)) => db.get_bug_by_bugid(bugid.trim()).await,
                _ => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "Provide one existing bug ID".into(),
                    ));
                }
            }
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let target = target
                .filter(|b| b.id != bug.id && b.duplicate_of_id.is_none())
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "Choose an existing canonical bug, distinct from this bug".into(),
                    )
                })?;
            // Marking a bug duplicate of one the caller cannot manage would
            // both disclose that the target exists and rewrite its history, so
            // that case answers exactly like a target that is not there.
            let target_access =
                bug_access(&state, &principal, target.id, target.assignee.as_deref())
                    .await
                    .map_err(bug_lookup_denial)?;
            if !target_access.can_manage() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Choose an existing canonical bug, distinct from this bug".into(),
                ));
            }
            let duplicate_of_id = target.id;
            db.mark_bug_as_duplicate(crate::db::MarkDuplicateBugParams {
                ephemeral_id: bug.id,
                canonical_id: duplicate_of_id,
                reasoning: reasoning.as_deref().unwrap_or("Marked as duplicate"),
                ..Default::default()
            })
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        BugAction::Assign { assignee, reason } => {
            let assignee = assignee.as_deref().map(str::trim).filter(|s| !s.is_empty());
            // A bare sanity check, not full validation: assignees are matched
            // by exact string, so a value that is obviously not an address
            // would create an assignment nobody can ever filter for.
            if let Some(who) = assignee
                && !is_plausible_email(who)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Assignee must be an email address".into(),
                ));
            }
            let assigner = [principal.email()];
            let notice = assignee.and_then(|who| {
                assignment_notice(&state, &bug, assigner[0], who, reason.as_deref())
                    .map(|notice| (who, notice))
            });
            let email = notice
                .as_ref()
                .map(|(who, notice)| crate::db::TransactionalEmail {
                    kind: crate::db::EmailKind::BugAssignment,
                    status: notice.status,
                    to_address: who,
                    cc_addresses: &assigner,
                    subject: &notice.subject,
                    body: &notice.body,
                });
            db.assign_bug(bug.id, assignee, reason.as_deref(), email.as_ref())
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        BugAction::EvaluateSecurity { reason } => {
            if bug.pipeline_state != crate::db::BugPipelineState::Succeeded
                || bug.duplicate_of_id.is_some()
                || !matches!(
                    bug.lifecycle_status,
                    crate::db::BugLifecycleStatus::Open
                        | crate::db::BugLifecycleStatus::Fixed
                        | crate::db::BugLifecycleStatus::Closed
                )
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Only verified canonical bugs (open, fixed, or closed) can be queued for security evaluation".into(),
                ));
            }
            let queued = db
                .request_bug_security_eval(bug.id, reason.as_deref())
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if !queued {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Only verified canonical bugs (open, fixed, or closed) can be queued for security evaluation".into(),
                ));
            }
        }
    }

    Ok(Json(serde_json::json!({ "status": "success" })))
}
#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    /// The patchset page sends its page size as limit=, the API's own name is
    /// per_page=; the route reads either, decoded as axum decodes it, bounded
    /// as the list endpoints bound theirs, and an edited address that is not
    /// a number falls back to the default rather than failing the request.
    #[test]
    fn patch_query_reads_limit_as_the_page_size() {
        let page_size = |uri: &str| {
            let parsed: axum::http::Uri = uri.parse().unwrap();
            let Query(query) = Query::<PatchQuery>::try_from_uri(&parsed)
                .unwrap_or_else(|e| panic!("{uri} was refused: {e}"));
            assert_eq!(query.page, Some(2), "{uri}");
            query.page_size()
        };
        let max = Some(crate::api::MAX_PATCHSET_PAGE_SIZE);
        for (query, expected) in [
            ("limit=10", Some(10)),
            ("per_page=10", Some(10)),
            ("limit=4294967295", max),
            ("limit=99999999999999999999", max),
            ("limit=101", max),
            ("limit=0", Some(1)),
            ("limit=-5", Some(1)),
            ("limit=-99999999999999999999", Some(1)),
            ("limit=%2B7", Some(7)),
            ("limit=abc", None),
            ("limit=7abc", None),
            ("limit=-", None),
            ("limit=", None),
            ("x=1", None),
            ("per_page=20&limit=10", Some(20)),
            ("limit=10&per_page=20", Some(20)),
            ("per_page=abc&limit=10", Some(10)),
        ] {
            let uri = format!("/api/patchset?id=7&page=2&{query}");
            assert_eq!(page_size(&uri), expected, "{uri}");
        }
    }

    #[test]
    fn test_thread_message_id_remains_unencoded() {
        assert_eq!(
            normalize_thread_message_id("<message/part%25@example.com>"),
            "message/part%25@example.com"
        );
    }

    #[test]
    fn test_generate_synthetic_id_format() {
        let id = generate_synthetic_id("test");
        assert!(id.starts_with("sashiko-test-"));
        assert!(id.ends_with("@sashiko.local"));
    }

    #[tokio::test]
    async fn test_api_token_endpoint_minting_and_attenuation() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let jwt_secret = "unit-test-jwt-secret".to_string();
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = false;
        settings.server.jwt_secret = Some(jwt_secret.clone());
        settings.server.acl = crate::settings::AclSettings {
            admins: vec!["operator@example.org".to_string()],
            security: vec!["security@example.org".to_string()],
            blocklist: vec!["revoked-sid-999".to_string()],
            ..Default::default()
        };
        let settings = Arc::new(settings);

        let local_token = crate::auth::LocalToken::generate().unwrap();
        let local_token_secret = local_token.secret().to_string();
        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings,
            db,
            event_tx,
            fetch_tx,
            ServerOptions {
                local_token: Some(local_token),
                ..Default::default()
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let op_session = crate::auth::create_token(
            "operator@example.org",
            &jwt_secret,
            Some("session".to_string()),
            3600,
        )
        .unwrap();
        let sec_session = crate::auth::create_token(
            "security@example.org",
            &jwt_secret,
            Some("session".to_string()),
            3600,
        )
        .unwrap();

        let client = reqwest::Client::new();
        // Mint default read-only token for self.
        let resp = client
            .post(format!("http://{}/api/auth/token", addr))
            .bearer_auth(&op_session)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["email"], "operator@example.org");
        assert_eq!(body["max_bug_access"], "read");
        assert_eq!(body["expires_in_days"], 30);
        let minted_token = body["token"].as_str().unwrap().to_string();

        // Minted api_token can list bugs.
        let list_resp = client
            .get(format!("http://{}/api/bugs", addr))
            .bearer_auth(&minted_token)
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);

        // Minted api_token cannot be refreshed at /api/auth/refresh.
        let refresh_resp = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .bearer_auth(&minted_token)
            .send()
            .await
            .unwrap();
        assert_eq!(refresh_resp.status(), StatusCode::FORBIDDEN);

        // Unauthenticated request to /api/auth/token is rejected with 401 before
        // reading or parsing the body.
        let unauth_unparsed = client
            .post(format!("http://{}/api/auth/token", addr))
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_unparsed.status(), StatusCode::UNAUTHORIZED);

        // Minted api_token cannot mint another token at /api/auth/token.
        let re_mint_resp = client
            .post(format!("http://{}/api/auth/token", addr))
            .bearer_auth(&minted_token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(re_mint_resp.status(), StatusCode::FORBIDDEN);

        // Non-operator cannot mint token for another email.
        let cross_resp = client
            .post(format!("http://{}/api/auth/token", addr))
            .bearer_auth(&sec_session)
            .json(&serde_json::json!({ "email": "operator@example.org" }))
            .send()
            .await
            .unwrap();
        assert_eq!(cross_resp.status(), StatusCode::FORBIDDEN);

        // Operator CAN mint token for another email.
        let op_cross_resp = client
            .post(format!("http://{}/api/auth/token", addr))
            .bearer_auth(&op_session)
            .json(&serde_json::json!({
                "email": "security@example.org",
                "max_bug_access": "comment",
                "expires_in_days": 7
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(op_cross_resp.status(), StatusCode::OK);

        // Local operator token (sashiko-cli auth token) CAN mint token for an email without a JWT session.
        let local_op_resp = client
            .post(format!("http://{}/api/auth/token", addr))
            .bearer_auth(&local_token_secret)
            .json(&serde_json::json!({
                "email": "security@example.org",
                "max_bug_access": "read",
                "expires_in_days": 30
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(local_op_resp.status(), StatusCode::OK);

        // Revoked sid in acl.blocklist is rejected by refresh_token and is_authorized.
        let revoked_session = crate::auth::create_token_with_session(
            "operator@example.org",
            &jwt_secret,
            Some("session".to_string()),
            3600,
            Some(100),
            Some("revoked-sid-999".to_string()),
        )
        .unwrap();
        let revoked_refresh = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .bearer_auth(&revoked_session)
            .send()
            .await
            .unwrap();
        assert_eq!(revoked_refresh.status(), StatusCode::FORBIDDEN);
        let revoked_cancel = client
            .post(format!("http://{}/api/patchset/cancel?id=1", addr))
            .bearer_auth(&revoked_session)
            .send()
            .await
            .unwrap();
        assert_eq!(revoked_cancel.status(), StatusCode::FORBIDDEN);
        let revoked_public = client
            .get(format!("http://{}/api/patchsets", addr))
            .bearer_auth(&revoked_session)
            .send()
            .await
            .unwrap();
        assert_eq!(revoked_public.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_local_token_authorizes_ingest_but_grants_no_identity() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        // Initialize an isolated temporary git repository with two commits.
        let temp_repo = tempfile::tempdir().unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["-c", "safe.bareRepository=all", "init", "-q", "-b", "main"])
            .output()
            .await
            .unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["config", "user.name", "Test User"])
            .output()
            .await
            .unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["config", "user.email", "test@example.com"])
            .output()
            .await
            .unwrap();
        std::fs::write(temp_repo.path().join("value1.txt"), "base\n").unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["add", "value1.txt"])
            .output()
            .await
            .unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["commit", "-q", "-s", "-m", "base"])
            .output()
            .await
            .unwrap();
        let head1_out = crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .await
            .unwrap();
        let existing_sha_1 = String::from_utf8(head1_out.stdout)
            .unwrap()
            .trim()
            .to_string();

        std::fs::write(temp_repo.path().join("value2.txt"), "second\n").unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["add", "value2.txt"])
            .output()
            .await
            .unwrap();
        crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["commit", "-q", "-s", "-m", "second"])
            .output()
            .await
            .unwrap();
        let head2_out = crate::git_cmd::in_dir_async(temp_repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .await
            .unwrap();
        let existing_sha_2 = String::from_utf8(head2_out.stdout)
            .unwrap()
            .trim()
            .to_string();

        // Everything that could authorize the request for another reason is
        // switched off, so only the token can be what admits it.
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = false;
        settings.server.acl = crate::settings::AclSettings::default();
        settings.git.repository_path = temp_repo.path().to_string_lossy().to_string();
        let settings = Arc::new(settings);

        let local_token = crate::auth::LocalToken::generate().unwrap();
        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, mut fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings,
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                local_token: Some(local_token.clone()),
                ..Default::default()
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let submit = format!("http://{}/api/submit", addr);
        let payload = serde_json::json!({
            "type": "remote",
            "sha": "1234567890abcdef1234567890abcdef12345678",
            "repo": "https://example.org/linux.git",
        });

        let anonymous = client
            .post(&submit)
            .json(&payload)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(anonymous, 403, "loopback alone must not ingest");

        // Refused before the body is parsed, so a body that is not JSON at
        // all draws the same 403, not a 400.
        let unparsed = client
            .post(&submit)
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(unparsed, 403, "the body was parsed before authorization");

        let unparsed_wrong_token = client
            .post(&submit)
            .bearer_auth("0".repeat(64))
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(unparsed_wrong_token, 401);

        let unparsed_authorized = client
            .post(&submit)
            .bearer_auth(local_token.secret())
            .header("content-type", "application/json")
            .body("not json")
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(
            unparsed_authorized, 400,
            "an authorized caller still gets the extractor's rejection"
        );

        let wrong = client
            .post(&submit)
            .bearer_auth("0".repeat(64))
            .json(&payload)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(
            wrong, 401,
            "a token this server did not write must not ingest"
        );

        let accepted = client
            .post(&submit)
            .bearer_auth(local_token.secret())
            .json(&payload)
            .send()
            .await
            .unwrap()
            .status();
        assert!(accepted.is_success(), "token was refused: {}", accepted);
        let req_missing_with_remote = fetch_rx
            .try_recv()
            .expect("fetch request must be queued for missing commit with remote repo");
        assert_eq!(
            req_missing_with_remote.repo_url.as_deref(),
            Some("https://example.org/linux.git")
        );

        // Missing commit with no repo URL is rejected immediately with 400.
        let missing_no_repo = client
            .post(&submit)
            .bearer_auth(local_token.secret())
            .json(&serde_json::json!({
                "type": "remote",
                "sha": "fedcba9876543210fedcba9876543210fedcba98",
            }))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(
            missing_no_repo, 400,
            "missing local commit without remote repo must be rejected with 400"
        );

        // Existing local commit with no remote repo URL is accepted and sets effective_repo to None.
        let local_no_repo = client
            .post(&submit)
            .bearer_auth(local_token.secret())
            .json(&serde_json::json!({
                "type": "remote",
                "sha": existing_sha_1,
            }))
            .send()
            .await
            .unwrap()
            .status();
        assert!(
            local_no_repo.is_success(),
            "existing local commit without repo was refused: {}",
            local_no_repo
        );
        let req_local_no_repo = fetch_rx
            .try_recv()
            .expect("fetch request must be queued for local commit");
        assert_eq!(req_local_no_repo.commit_hash, existing_sha_1);
        assert_eq!(
            req_local_no_repo.repo_url, None,
            "effective_repo must be None for local commit"
        );

        // Existing local commit with redundant remote repo URL is accepted and clears effective_repo to None.
        let local_with_redundant_repo = client
            .post(&submit)
            .bearer_auth(local_token.secret())
            .json(&serde_json::json!({
                "type": "remote",
                "sha": existing_sha_2,
                "repo": "https://example.org/linux.git",
            }))
            .send()
            .await
            .unwrap()
            .status();
        assert!(
            local_with_redundant_repo.is_success(),
            "existing local commit with remote repo was refused: {}",
            local_with_redundant_repo
        );
        let req_local_with_redundant = fetch_rx
            .try_recv()
            .expect("fetch request must be queued for local commit with redundant repo");
        assert_eq!(req_local_with_redundant.commit_hash, existing_sha_2);
        assert_eq!(
            req_local_with_redundant.repo_url, None,
            "effective_repo must be cleared to None when commit already exists locally"
        );

        // The token is an authority, not an identity, so it cannot act on a
        // bug however local its holder is.
        let bug_action = client
            .post(format!("http://{}/api/bug/action?bugid=linux-1", addr))
            .bearer_auth(local_token.secret())
            .json(&serde_json::json!({"action": {"kind": "close"}}))
            .send()
            .await
            .unwrap()
            .status();
        assert!(
            !bug_action.is_success(),
            "token reached a bug route: {}",
            bug_action
        );
    }

    #[tokio::test]
    async fn test_bug_input_endpoint_serves_per_bug_payload() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let make_bug = |bugid: &str, title: &str| crate::db::NewBug {
            bugid: bugid.to_string(),
            title: title.to_string(),
            lifecycle_status: crate::db::BugLifecycleStatus::New,
            pipeline_state: crate::db::BugPipelineState::Pending,
            assignee: None,
            reporter: "sashiko".to_string(),
            reported_at: 100,
            discovered_in_patchset_id: None,
            discovered_in_patch_id: None,
            discovered_in_commit: None,
            source_ref: None,
            vector_json: None,
            duplicate_of_id: None,
            subsystems: vec![],
        };

        let canonical = db
            .create_bug_with_enrichment(
                &make_bug("linux-canonical", "UAF in canonical path"),
                Some(&crate::db::NewBugEnrichment {
                    kind: "candidate".to_string(),
                    tool: "sashiko:linux_patch_review".to_string(),
                    model: Some("test-model".to_string()),
                    created_at: 100,
                    content: Some("canonical reasoning".to_string()),
                    data_json: Some(serde_json::json!({"problem": "canonical problem"})),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let duplicate = db
            .create_bug_with_enrichment(
                &make_bug("linux-duplicate", "UAF spotted again"),
                Some(&crate::db::NewBugEnrichment {
                    kind: "candidate".to_string(),
                    tool: "sashiko:linux_patch_review".to_string(),
                    model: Some("test-model".to_string()),
                    created_at: 200,
                    content: Some("duplicate reasoning".to_string()),
                    data_json: Some(serde_json::json!({"problem": "duplicate problem"})),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        db.mark_bug_as_duplicate(crate::db::MarkDuplicateBugParams {
            preserve_triage: false,
            ephemeral_id: duplicate,
            canonical_id: canonical,
            reasoning: "same defect",
            logs: None,
            tokens_in: None,
            tokens_out: None,
            tokens_cached: None,
        })
        .await
        .unwrap();

        // Bug routes require a resolved principal. Testing mode supplies an
        // operator one, so that this test exercises the handler rather than
        // the authorization layer, which is covered separately.
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = true;
        let settings = Arc::new(settings);
        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings,
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions::default(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let canonical_input: serde_json::Value = reqwest::get(format!(
            "http://{}/api/bug/input?bugid=linux-canonical",
            addr
        ))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(canonical_input["bugid"], "linux-canonical");
        let inputs = canonical_input["inputs"].as_array().unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["input"]["problem"], "canonical problem");

        // A duplicate resolves to the payload that produced it, not to the
        // canonical bug's payload.
        let duplicate_input: serde_json::Value =
            reqwest::get(format!("http://{}/api/bug/input?id={}", addr, duplicate))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        let inputs = duplicate_input["inputs"].as_array().unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["input"]["problem"], "duplicate problem");
        assert_eq!(inputs[0]["model"], "test-model");

        let missing = reqwest::get(format!("http://{}/api/bug/input?id=999999", addr))
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);

        // Testing mode has no email identity, so assignee=me must be rejected.
        let me_without_email = reqwest::get(format!("http://{}/api/bugs?assignee=me", addr))
            .await
            .unwrap();
        assert_eq!(me_without_email.status(), 400);
    }

    #[tokio::test]
    async fn test_bug_endpoints() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let bug_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-12345678".to_string(),
                title: "UAF in test_device".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 123456,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "drivers/net",
                )],
            })
            .await
            .unwrap();

        db.add_bug_enrichment(
            bug_id,
            &crate::db::NewBugEnrichment {
                kind: "severity_calibration".to_string(),
                tool: "sashiko".to_string(),
                model: None,
                author: None,
                created_at: 123456,
                content: Some("Trace".to_string()),
                data_json: Some(serde_json::json!({
                    "severity": "Critical",
                    "severity_int": 4,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        db.add_bug_enrichment(
            bug_id,
            &crate::db::NewBugEnrichment {
                kind: "report".to_string(),
                tool: "sashiko".to_string(),
                model: None,
                author: None,
                created_at: 123457,
                content: Some("Inline review".to_string()),
                data_json: None,
                tokens_in: None,
                tokens_out: None,
                tokens_cached: None,
                logs: Some("[{\"role\":\"user\",\"content\":\"test\"}]".to_string()),
            },
        )
        .await
        .unwrap();

        // Bug reads need a principal with authority over the bug. The security
        // list reads every bug and holds no other capability, which keeps the
        // capability assertions further down honest.
        const SECRET: &str = "bug-test-secret-12345678901234567890";
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.project.kind = Some(crate::project::ProjectId::Linux);
        settings.server.jwt_secret = Some(SECRET.to_string());
        settings.server.acl.security = vec!["security@example.org".to_string()];
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        settings.server.acl.blocklist = Vec::new();

        let settings = Arc::new(settings);
        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);

        // The capability assertions further down turn on this, since an
        // identity in the security list holds no capability of its own.
        let local_token = crate::auth::LocalToken::generate().unwrap();

        let app = build_router(
            settings.clone(),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                dry_run: true,
                local_token: Some(local_token.clone()),
                ..Default::default()
            },
        );

        let token = crate::auth::create_token(
            "security@example.org",
            SECRET,
            Some("session".to_string()),
            3600,
        )
        .unwrap();
        let mut auth_headers = reqwest::header::HeaderMap::new();
        auth_headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token).parse().unwrap(),
        );
        let client = reqwest::Client::builder()
            .default_headers(auth_headers)
            .build()
            .unwrap();
        let get = |url: String| client.get(url).send();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Test 1: get_bug by bugid (logs omitted)
        let res = get(format!("http://{}/api/bug?bugid=linux-12345678", addr))
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let json: serde_json::Value = res.json().await.unwrap();
        assert_eq!(json["bugid"], "linux-12345678");
        assert_eq!(json["problem"], "UAF in test_device");
        assert!(json["logs"].is_null());
        assert!(json.get("enrichments").is_none());
        assert!(json.get("raw_input").is_none());
        assert_eq!(json["evidence"]["count"], 1);
        assert_eq!(json["evidence"]["activity"].as_array().unwrap().len(), 4);

        // Test 1c: get_bug_enrichments
        let res_enrich = get(format!(
            "http://{}/api/bug/enrichments?bugid=linux-12345678",
            addr
        ))
        .await
        .unwrap();
        assert_eq!(res_enrich.status(), 200);
        let enrich_json: serde_json::Value = res_enrich.json().await.unwrap();
        assert_eq!(enrich_json.as_array().unwrap().len(), 4);
        assert!(
            enrich_json
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "report")
        );

        // Test 1b: get_bug by legacy slug param
        let res_slug = get(format!("http://{}/api/bug?slug=linux-12345678", addr))
            .await
            .unwrap();
        assert_eq!(res_slug.status(), 200);

        // Test 2: get_bug_logs by bugid
        let res_logs = get(format!("http://{}/api/bug/logs?bugid=linux-12345678", addr))
            .await
            .unwrap();
        assert_eq!(res_logs.status(), 200);
        let logs_json: serde_json::Value = res_logs.json().await.unwrap();
        assert!(logs_json.is_array());
        assert_eq!(logs_json[0]["role"], "user");

        // Test 2b: get_bug_logs by legacy slug param
        let res_logs_slug = get(format!("http://{}/api/bug/logs?slug=linux-12345678", addr))
            .await
            .unwrap();
        assert_eq!(res_logs_slug.status(), 200);

        // Test 2b: get_bug_logs by id
        let res_logs_id = get(format!("http://{}/api/bug/logs?id={}", addr, bug_id))
            .await
            .unwrap();
        assert_eq!(res_logs_id.status(), 200);

        // Test 3: list_bugs with subsystem filter
        let res_sub = get(format!("http://{}/api/bugs?subsystem=drivers/net", addr))
            .await
            .unwrap();
        assert_eq!(res_sub.status(), 200);
        let list_json: serde_json::Value = res_sub.json().await.unwrap();
        assert_eq!(list_json["total"], 1);
        assert_eq!(list_json["items"].as_array().unwrap().len(), 1);
        assert!(list_json["items"][0]["logs"].is_null());

        // Test 3a: list_bugs with hierarchical parent subsystem filter ("drivers" matches "drivers/net")
        let res_hier = get(format!("http://{}/api/bugs?subsystem=drivers", addr))
            .await
            .unwrap();
        assert_eq!(res_hier.status(), 200);
        let hier_json: serde_json::Value = res_hier.json().await.unwrap();
        assert_eq!(hier_json["total"], 1);

        // Test 3b: list_bugs with non-matching subsystem filter
        let res_other_sub = get(format!("http://{}/api/bugs?subsystem=btrfs", addr))
            .await
            .unwrap();
        assert_eq!(res_other_sub.status(), 200);
        let empty_list: serde_json::Value = res_other_sub.json().await.unwrap();
        assert_eq!(empty_list["total"], 0);

        // Test 3c: list_bugs with lifecycle filter
        let res_status = get(format!("http://{}/api/bugs?lifecycle_status=new", addr))
            .await
            .unwrap();
        assert_eq!(res_status.status(), 200);
        let status_json: serde_json::Value = res_status.json().await.unwrap();
        assert_eq!(status_json["total"], 1);

        // Test 3d: list_bugs with lifecycle filter mismatch
        let res_open = get(format!("http://{}/api/bugs?lifecycle_status=open", addr))
            .await
            .unwrap();
        assert_eq!(res_open.status(), 200);
        let open_json: serde_json::Value = res_open.json().await.unwrap();
        assert_eq!(open_json["total"], 0);

        // Test 3d1: the historical status spelling still selects the lifecycle
        // axis, so bookmarked URLs keep working.
        let res_alias = get(format!("http://{}/api/bugs?status=new", addr))
            .await
            .unwrap();
        assert_eq!(res_alias.status(), 200);
        let alias_json: serde_json::Value = res_alias.json().await.unwrap();
        assert_eq!(alias_json["total"], 1);

        // Test 3d2: the pipeline axis is filterable independently.
        let res_pipeline = get(format!("http://{}/api/bugs?pipeline_state=pending", addr))
            .await
            .unwrap();
        assert_eq!(res_pipeline.status(), 200);
        let pipeline_json: serde_json::Value = res_pipeline.json().await.unwrap();
        assert_eq!(pipeline_json["total"], 1);

        // Test 3d3: an unknown state is rejected rather than silently matching
        // nothing, which would look identical to an empty result set.
        let res_bogus = get(format!("http://{}/api/bugs?lifecycle_status=raw", addr))
            .await
            .unwrap();
        assert_eq!(res_bogus.status(), 400);

        // Test 3e: list_bugs with sorting
        let res_sort = get(format!(
            "http://{}/api/bugs?sort_by=severity&sort_order=desc",
            addr
        ))
        .await
        .unwrap();
        assert_eq!(res_sort.status(), 200);

        // Test 3f: list_bugs with multi-subsystem filter (subsystems parameter)
        let res_multi = get(format!(
            "http://{}/api/bugs?subsystems=drivers/net,btrfs",
            addr
        ))
        .await
        .unwrap();
        assert_eq!(res_multi.status(), 200);
        let multi_json: serde_json::Value = res_multi.json().await.unwrap();
        assert_eq!(multi_json["total"], 1);

        // Test 3g: list_bugs with comma-separated single subsystem parameter
        let res_comma = get(format!("http://{}/api/bugs?subsystem=drivers/net,fs", addr))
            .await
            .unwrap();
        assert_eq!(res_comma.status(), 200);
        let comma_json: serde_json::Value = res_comma.json().await.unwrap();
        assert_eq!(comma_json["total"], 1);

        // Test 3h: list_bugs with non-matching multi-subsystem
        let res_multi_none = get(format!("http://{}/api/bugs?subsystems=btrfs,ext4", addr))
            .await
            .unwrap();
        assert_eq!(res_multi_none.status(), 200);
        let multi_none_json: serde_json::Value = res_multi_none.json().await.unwrap();
        assert_eq!(multi_none_json["total"], 0);

        // Test 3i: GET /api/bugs/subsystems with lifecycle_status=new
        let res_subs_api = get(format!(
            "http://{}/api/bugs/subsystems?lifecycle_status=new",
            addr
        ))
        .await
        .unwrap();
        assert_eq!(res_subs_api.status(), 200);
        let subs_json: serde_json::Value = res_subs_api.json().await.unwrap();
        let subs_arr = subs_json.as_array().unwrap();
        assert_eq!(subs_arr.len(), 1);
        assert_eq!(subs_arr[0]["name"], "drivers/net");
        assert_eq!(subs_arr[0]["count"], 1);
        assert_eq!(subs_arr[0]["open_bugs"], 1);

        // Test 3j: GET /api/subsystems alias
        let res_subs_alias = get(format!(
            "http://{}/api/subsystems?lifecycle_status=new",
            addr
        ))
        .await
        .unwrap();
        assert_eq!(res_subs_alias.status(), 200);

        // Test 3k: GET /api/bugs/subsystems with lifecycle_status=open (should
        // skip 0-bug entries)
        let res_subs_open = get(format!(
            "http://{}/api/bugs/subsystems?lifecycle_status=open",
            addr
        ))
        .await
        .unwrap();
        assert_eq!(res_subs_open.status(), 200);
        let open_subs_json: serde_json::Value = res_subs_open.json().await.unwrap();
        assert_eq!(open_subs_json.as_array().unwrap().len(), 0);

        // Test 3l: duplicate linking on get_bug
        let dup_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-dup-endpoint".to_string(),
                title: "Duplicate issue".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 123457,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "drivers/net",
                )],
            })
            .await
            .unwrap();
        db.mark_bug_as_duplicate(crate::db::MarkDuplicateBugParams {
            preserve_triage: false,
            ephemeral_id: dup_id,
            canonical_id: bug_id,
            reasoning: "Dup of test_device",
            logs: None,
            tokens_in: None,
            tokens_out: None,
            tokens_cached: None,
        })
        .await
        .unwrap();

        // Check duplicate_of on the duplicate bug
        let res_dup = get(format!("http://{}/api/bug?id={}", addr, dup_id))
            .await
            .unwrap();
        assert_eq!(res_dup.status(), 200);
        let dup_resp: serde_json::Value = res_dup.json().await.unwrap();
        assert_eq!(dup_resp["duplicate_of"]["id"], bug_id);
        assert_eq!(dup_resp["duplicate_of"]["bugid"], "linux-12345678");

        // Check duplicates array on canonical bug
        let res_canon = get(format!("http://{}/api/bug?id={}", addr, bug_id))
            .await
            .unwrap();
        assert_eq!(res_canon.status(), 200);
        let canon_resp: serde_json::Value = res_canon.json().await.unwrap();
        assert_eq!(canon_resp["duplicates"].as_array().unwrap().len(), 1);
        assert_eq!(canon_resp["duplicates"][0]["id"], dup_id);

        // Test 4: redirect_bug and /bug/<bugid>.md markdown prompt
        let no_redirect = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let res = no_redirect
            .get(format!("http://{}/bug/pb-12345678", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 307);
        assert_eq!(
            res.headers().get("location").unwrap().to_str().unwrap(),
            "/#/bug/pb-12345678"
        );

        let md_res = no_redirect
            .get(format!("http://{}/bug/linux-12345678.md", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(md_res.status(), 200);
        assert_eq!(
            md_res
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            md_res
                .headers()
                .get(axum::http::header::X_CONTENT_TYPE_OPTIONS)
                .unwrap()
                .to_str()
                .unwrap(),
            "nosniff"
        );
        let md_body = md_res.text().await.unwrap();
        assert!(md_body.contains("# Fix Linux Kernel Bug:"));
        assert!(md_body.contains("- **Bug ID**: `linux-12345678`"));
        assert!(md_body.contains(&format!("Closes: http://{}/#/bug/linux-12345678", addr)));
        assert!(md_body.contains("Reported-by: Sashiko <sashiko@sashiko.dev>"));

        let empty_stem = no_redirect
            .get(format!("http://{}/bug/.md", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(empty_stem.status(), 404);

        // Test 5: bug_action. The security list may comment on any bug.
        let action_res = client
            .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
            .json(&serde_json::json!({
                "action": "comment",
                "content": "A new test comment via API"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(action_res.status(), 200);

        // Closing rewrites the bug's state, which the security list may not do
        // outside its own subsystems.
        let refused = client
            .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
            .json(&serde_json::json!({"action":"close", "reason":"Fixed upstream"}))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 403);
        assert_eq!(
            refused.text().await.unwrap(),
            "This action requires maintainer authority over the bug."
        );

        let operator_token = crate::auth::create_token(
            "operator@example.org",
            SECRET,
            Some("session".to_string()),
            3600,
        )
        .unwrap();
        let close = reqwest::Client::new()
            .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
            .bearer_auth(operator_token)
            .json(&serde_json::json!({"action":"close", "reason":"Fixed upstream", "tool":"web"}))
            .send()
            .await
            .unwrap();
        assert_eq!(close.status(), 200);
        let stored = db.get_bug(bug_id).await.unwrap().unwrap();
        let comment = stored
            .enrichments
            .iter()
            .find(|e| e.content.as_deref() == Some("Fixed upstream"))
            .unwrap();
        assert_eq!(comment.author.as_deref(), Some("operator@example.org"));
        assert_eq!(comment.tool, "web");
        assert!(comment.model.is_none());
        let raw: serde_json::Value = get(format!("http://{}/api/bug/raw?id={}", addr, bug_id))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(raw["records"].as_array().unwrap().len(), 2);
        assert!(
            raw["records"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|b| b["enrichments"].as_array().unwrap())
                .any(|e| e["logs"].as_str().is_some_and(|s| s.contains("test")))
        );
        let missing = get(format!("http://{}/api/bug/raw?id=999999", addr))
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);

        // Test 6: get_config reports capabilities, and a remote unauthenticated
        // action is denied with a clear message. Bug authority is deliberately
        // absent from that report, since it is per bug rather than global.
        //
        // The security list holds no capability of its own, so an identity
        // alone reports none, however local the caller is.
        let cfg_identity: serde_json::Value = get(format!("http://{}/api/config", addr))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cfg_identity["project"], "Linux");
        assert_eq!(cfg_identity["permissions"]["review"], false);
        assert!(cfg_identity["permissions"]["action"].is_null());

        // Presenting the token the server published is what grants them.
        let cfg_local: serde_json::Value = reqwest::Client::new()
            .get(format!("http://{}/api/config", addr))
            .bearer_auth(local_token.secret())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cfg_local["permissions"]["review"], true);
        assert!(cfg_local["permissions"]["action"].is_null());

        let remote_denied = reqwest::Client::new()
            .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
            .header("x-forwarded-for", "203.0.113.1")
            .json(&serde_json::json!({
                "action": "comment",
                "content": "Attempt by remote guest"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(remote_denied.status(), 401);
        let err_msg = remote_denied.text().await.unwrap();
        assert_eq!(err_msg, "Please log in to access bugs repository.");
    }

    #[tokio::test]
    async fn test_acl_blocklist_authorization_and_auth_endpoints() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let mut base_settings = crate::settings::Settings::new().unwrap();
        base_settings.server.jwt_secret = Some("test_jwt_secret_12345678901234567890".to_string());
        base_settings.server.testing_mode = false;
        base_settings.server.acl.admins = vec!["admin@example.com".to_string()];
        base_settings.server.acl.review = vec!["reviewer@example.com".to_string()];
        base_settings.server.acl.blocklist = vec![
            "blocked@example.com".to_string(),
            "admin@example.com".to_string(),
        ];

        let settings = Arc::new(base_settings);
        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);

        let app = build_router(
            settings.clone(),
            db.clone(),
            event_tx.clone(),
            fetch_tx.clone(),
            ServerOptions {
                dry_run: true,
                ..Default::default()
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();

        // 1. request_link for blocklisted email (even though it's in admins) -> 200 OK (unconditional)
        let res_blocked_admin = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "admin@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_blocked_admin.status(), 200);

        // 2. request_link for blocklisted email with case variations -> 200 OK (unconditional)
        let res_blocked_case = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "BLOCKED@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_blocked_case.status(), 200);

        // 3. request_link for allowed email -> 200 OK
        let res_allowed = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "reviewer@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_allowed.status(), 200);

        // 4. verify_link for blocklisted email -> 403 Forbidden
        let secret = "test_jwt_secret_12345678901234567890";
        let blocked_token = crate::auth::create_token(
            "blocked@example.com",
            secret,
            Some("sign_in_link".to_string()),
            1800,
        )
        .unwrap();

        let res_verify_blocked = client
            .get(format!(
                "http://{}/api/auth/verify?token={}",
                addr, blocked_token
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(res_verify_blocked.status(), 403);

        // 5. verify_link for allowed email -> 200 OK and returns session token
        let allowed_token = crate::auth::create_token(
            "reviewer@example.com",
            secret,
            Some("sign_in_link".to_string()),
            1800,
        )
        .unwrap();

        let res_verify_allowed = client
            .get(format!(
                "http://{}/api/auth/verify?token={}",
                addr, allowed_token
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(res_verify_allowed.status(), 200);
        let session_json: serde_json::Value = res_verify_allowed.json().await.unwrap();
        let session_token = session_json["token"].as_str().unwrap();
        let session_claims = crate::auth::verify_token(session_token, secret).unwrap();
        assert_eq!(
            session_claims.exp - session_claims.iat.unwrap(),
            SESSION_TOKEN_LIFETIME_SECONDS
        );

        // 6. refresh_token for blocklisted email session -> 403 Forbidden
        let blocked_session_token = crate::auth::create_token(
            "blocked@example.com",
            secret,
            Some("session".to_string()),
            SESSION_TOKEN_LIFETIME_SECONDS,
        )
        .unwrap();

        unsafe {
            std::env::set_var("JWT_SECRET", secret);
        }

        let res_refresh_blocked = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .header("Authorization", format!("Bearer {}", blocked_session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(res_refresh_blocked.status(), 403);

        // 7. refresh_token for allowed email session -> 200 OK
        let res_refresh_allowed = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .header("Authorization", format!("Bearer {}", session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(res_refresh_allowed.status(), 200);
        let refreshed_json: serde_json::Value = res_refresh_allowed.json().await.unwrap();
        let refreshed_claims =
            crate::auth::verify_token(refreshed_json["token"].as_str().unwrap(), secret).unwrap();
        assert!(
            refreshed_claims.exp >= session_claims.iat.unwrap() + SESSION_TOKEN_LIFETIME_SECONDS
        );

        // Sign-in link token cannot be used directly as a session API token
        let res_bearer_sign_in = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .header("Authorization", format!("Bearer {}", allowed_token))
            .send()
            .await
            .unwrap();
        assert_eq!(res_bearer_sign_in.status(), 401);

        // Session token whose initial issue date is 31 days old (< 1 year) can still be refreshed
        let month_old_iat = u64::try_from(chrono::Utc::now().timestamp())
            .unwrap_or(0)
            .saturating_sub(31 * 86400);
        let month_old_session_token = crate::auth::create_token_with_session(
            "reviewer@example.com",
            secret,
            Some("session".to_string()),
            SESSION_TOKEN_LIFETIME_SECONDS,
            Some(month_old_iat),
            Some("month-old-session-id".to_string()),
        )
        .unwrap();
        let res_month_old_refresh = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .header(
                "Authorization",
                format!("Bearer {}", month_old_session_token),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(res_month_old_refresh.status(), 200);

        // Session token whose initial issue date is older than 1 year cannot be refreshed
        let old_iat = u64::try_from(chrono::Utc::now().timestamp())
            .unwrap_or(0)
            .saturating_sub(366 * 86400);
        let expired_session_token = crate::auth::create_token_with_session(
            "reviewer@example.com",
            secret,
            Some("session".to_string()),
            SESSION_TOKEN_LIFETIME_SECONDS,
            Some(old_iat),
            Some("old-session-id".to_string()),
        )
        .unwrap();
        let res_expired_refresh = client
            .post(format!("http://{}/api/auth/refresh", addr))
            .header("Authorization", format!("Bearer {}", expired_session_token))
            .send()
            .await
            .unwrap();
        assert_eq!(res_expired_refresh.status(), 401);

        // 8. Test is_authorized directly:
        let mut proxy_headers = axum::http::HeaderMap::new();
        proxy_headers.insert("x-forwarded-for", "203.0.113.195".parse().unwrap());
        let state_arc = Arc::new(AppState {
            settings: settings.clone(),
            db: db.clone(),
            sender: event_tx,
            fetch_sender: fetch_tx,
            read_only: false,
            forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
            allow_all_submit: false,
            smtp_enabled: false,
            dry_run: true,
            local_token: None,
            email_worker_heartbeat: None,
            sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
            stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
            stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
            stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
            messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
            pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
            stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
            project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
            stats_api: StatsApiResources::new(),
        });

        let blocked_user = crate::auth::AuthUser::new("blocked@example.com");
        assert!(!is_authorized(
            &state_arc,
            &proxy_headers,
            Some(&blocked_user),
            crate::settings::Permission::Review,
        ));

        let empty_headers = axum::http::HeaderMap::new();
        assert!(!is_authorized(
            &state_arc,
            &empty_headers,
            Some(&blocked_user),
            crate::settings::Permission::Review,
        ));

        let allowed_user = crate::auth::AuthUser::new("reviewer@example.com");
        assert!(is_authorized(
            &state_arc,
            &proxy_headers,
            Some(&allowed_user),
            crate::settings::Permission::Review
        ));
    }

    #[tokio::test]
    async fn test_sign_in_link_email_delivery_and_logging() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.jwt_secret = Some("test-jwt-secret-for-email-delivery-123".to_string());
        settings.server.testing_mode = false;
        settings.server.public_base_url = Some("https://sashiko.dev".to_string());
        settings.server.acl.admins = vec!["maintainer@example.org".to_string()];
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(587),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            Arc::new(settings),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                smtp_enabled: true,
                ..Default::default()
            },
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let res = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .header("x-forwarded-for", "198.51.100.24, 10.0.0.1")
            .json(&serde_json::json!({ "email": "maintainer@example.org" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        let email = db
            .lock_pending_email()
            .await
            .unwrap()
            .expect("email was queued in outbox");
        assert_eq!(email.kind, crate::db::EmailKind::SignInLink);
        assert_eq!(email.status, "Sending");
        assert_eq!(email.to_addresses, r#"["maintainer@example.org"]"#);
        assert_eq!(email.subject, "[sashiko] Your sign-in link");
        assert!(
            email
                .body
                .contains("https://sashiko.dev/auth/verify#token=")
        );
        assert!(email.body.contains("Requested from 198.51.100.24."));
        assert!(email.body.contains("Open this link within 30 minutes"));
        assert!(
            email
                .body
                .contains("-- \nSashiko AI review · https://sashiko.dev")
        );
    }

    #[tokio::test]
    async fn test_bug_assignment_emails_only_a_new_assignee() {
        const SECRET: &str = "bug-assign-secret-123456789012345678901";
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();
        let bug_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-assign01".to_string(),
                title: "UAF in\nbtrfs".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 123456,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "BTRFS FILE SYSTEM",
                )],
            })
            .await
            .unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = false;
        settings.server.read_only = false;
        settings.server.jwt_secret = Some(SECRET.to_string());
        settings.server.public_base_url = Some("https://sashiko.dev".to_string());
        settings.server.acl.admins = vec!["lead@example.org".to_string()];
        settings.server.acl.blocklist = vec!["revoked@example.org".to_string()];
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(587),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            Arc::new(settings),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                smtp_enabled: true,
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let token = crate::auth::create_token(
            "lead@example.org",
            SECRET,
            Some("session".to_string()),
            3600,
        )
        .unwrap();
        let assign = |assignee: Option<&str>, reason: Option<&str>| {
            client
                .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
                .header("Authorization", format!("Bearer {}", token))
                .json(&serde_json::json!({
                    "action": "assign",
                    "assignee": assignee,
                    "reason": reason,
                }))
                .send()
        };

        let res = assign(Some("dev@example.org"), Some("Could you take this?"))
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let email = db
            .lock_pending_email()
            .await
            .unwrap()
            .expect("assignment notice queued");
        assert_eq!(email.kind, crate::db::EmailKind::BugAssignment);
        assert_eq!(email.to_addresses, r#"["dev@example.org"]"#);
        assert_eq!(email.cc_addresses, r#"["lead@example.org"]"#);
        assert_eq!(
            email.subject,
            "[sashiko] lead@example.org assigned you a bug: UAF in btrfs"
        );
        assert!(
            email
                .body
                .starts_with("lead@example.org assigned you this Sashiko bug report:\n\n")
        );
        assert!(
            email
                .body
                .contains("  UAF in btrfs\n  https://sashiko.dev/bug/linux-assign01\n")
        );
        assert!(
            email
                .body
                .contains("Their note:\n\n  Could you take this?\n\n")
        );
        assert!(
            email
                .body
                .contains("Questions about the assignment go to lead@example.org")
        );
        db.mark_email_sent(email.id).await.unwrap();

        // The same assignee again, in either case, a list, Sashiko's own,
        // a blocklisted or a non-plain address, a self-assignment and an
        // unassignment queue no notice.
        for assignee in [
            Some("dev@example.org"),
            Some("Dev@example.org"),
            Some("kvmarm@lists.linux.dev"),
            Some("sashiko@sashiko.dev"),
            Some("revoked@example.org"),
            Some("x<y@example.com>@example.org"),
            Some("lead@example.org"),
            None,
        ] {
            let res = assign(assignee, None).await.unwrap();
            assert_eq!(res.status(), 200);
        }
        assert!(db.lock_pending_email().await.unwrap().is_none());
        assert_eq!(db.get_bug(bug_id).await.unwrap().unwrap().assignee, None);
    }

    #[test]
    fn test_bug_assignment_email_bounds_the_title_and_note() {
        let title = "é".repeat(100);
        let link = "https://sashiko.dev/bug/linux-x";
        let base = "https://sashiko.dev";
        let (subject, body) =
            build_bug_assignment_email("lead@example.org", &title, link, Some("   "), base);
        assert!(subject.ends_with(&format!("{}...", "é".repeat(40))));
        assert!(body.contains(&title));
        assert!(!body.contains("Their note"));

        let note = "x".repeat(ASSIGNMENT_NOTE_BYTES + 1);
        let (_, body) =
            build_bug_assignment_email("lead@example.org", "t", link, Some(&note), base);
        assert!(body.contains(&format!("  {}\n", "x".repeat(ASSIGNMENT_NOTE_BYTES))));
        assert!(!body.contains(&note));
        assert!(body.contains("  [...] The full note is on the bug page.\n"));
    }

    #[tokio::test]
    async fn test_request_link_unconditional_response_equivalence() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(587),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });
        settings.server.jwt_secret = Some("test_jwt_secret_12345678901234567890".to_string());
        settings.server.testing_mode = false;
        settings.server.public_base_url = Some("https://sashiko.dev".to_string());
        settings
            .server
            .acl
            .bug_reporters
            .push("eligible@example.com".to_string());
        settings
            .server
            .acl
            .blocklist
            .push("blocklisted@example.com".to_string());

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = tokio::sync::mpsc::channel(10);
        let app = build_router(
            Arc::new(settings),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                smtp_enabled: true,
                ..Default::default()
            },
        );

        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();

        // 1. Eligible address
        let res_eligible = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "eligible@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_eligible.status(), 200);
        let bytes_eligible = res_eligible.bytes().await.unwrap();

        // 2. Ineligible (unknown) address
        let res_ineligible = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "unregistered@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_ineligible.status(), 200);
        let bytes_ineligible = res_ineligible.bytes().await.unwrap();

        // 3. Blocklisted address
        let res_blocklisted = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "blocklisted@example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_blocklisted.status(), 200);
        let bytes_blocklisted = res_blocklisted.bytes().await.unwrap();

        // 4. Malformed address
        let res_malformed_email = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "not-an-email" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_malformed_email.status(), 200);
        let bytes_malformed_email = res_malformed_email.bytes().await.unwrap();

        // 5. Malformed payload
        let res_malformed_json = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .header("Content-Type", "application/json")
            .body("{not valid json")
            .send()
            .await
            .unwrap();
        assert_eq!(res_malformed_json.status(), 200);
        let bytes_malformed_json = res_malformed_json.bytes().await.unwrap();

        // All responses must be byte-identical
        assert_eq!(bytes_eligible, bytes_ineligible);
        assert_eq!(bytes_eligible, bytes_blocklisted);
        assert_eq!(bytes_eligible, bytes_malformed_email);
        assert_eq!(bytes_eligible, bytes_malformed_json);

        // Only the eligible address must have queued an email
        let queued = db
            .lock_pending_email()
            .await
            .unwrap()
            .expect("eligible email queued");
        assert_eq!(queued.to_addresses, r#"["eligible@example.com"]"#);
        assert!(db.lock_pending_email().await.unwrap().is_none());
    }

    #[test]
    fn test_stats_api_guard_rate_concurrency_and_proxy_ip() {
        let guard = StatsApiGuard::with_max_inflight(2);
        // Single flooding IP exhausts its own burst without starving another IP.
        let mut allowed_a = 0;
        for _ in 0..40 {
            if guard.check_rate("198.51.100.10") {
                allowed_a += 1;
            }
        }
        assert_eq!(allowed_a, STATS_PER_IP_BURST as usize);
        assert!(!guard.check_rate("198.51.100.10"));
        assert!(guard.check_rate("198.51.100.11"));

        // Concurrency permits cap in-flight work and release cleanly on drop.
        let p1 = guard.try_acquire_inflight();
        let p2 = guard.try_acquire_inflight();
        assert!(p1.is_some() && p2.is_some());
        assert!(guard.try_acquire_inflight().is_none());
        drop(p1);
        assert!(guard.try_acquire_inflight().is_some());

        // Public peers cannot spoof X-Forwarded-For; trusted loopback proxies
        // resolve to the rightmost proxy-appended client IP.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "203.0.113.1, 198.51.100.77".parse().unwrap(),
        );
        let public_peer: SocketAddr = "198.51.100.5:44321".parse().unwrap();
        assert_eq!(
            stats_rate_limit_client_ip(Some(public_peer), &headers),
            "198.51.100.5"
        );
        let loopback_peer: SocketAddr = "127.0.0.1:44321".parse().unwrap();
        assert_eq!(
            stats_rate_limit_client_ip(Some(loopback_peer), &headers),
            "198.51.100.77"
        );
    }

    #[test]
    fn test_sign_in_link_rate_limiter_buckets() {
        let limiter = SignInLinkRateLimiter::new();

        // 1. Per-address limit (3 per 15 mins)
        assert!(limiter.check_and_record("dev@example.org", "192.0.2.1"));
        assert!(limiter.check_and_record("dev@example.org", "192.0.2.2"));
        assert!(limiter.check_and_record("dev@example.org", "192.0.2.3"));
        // 4th attempt for the same address fails even from another IP
        assert!(!limiter.check_and_record("dev@example.org", "192.0.2.4"));

        // Another address from 192.0.2.1 still succeeds
        assert!(limiter.check_and_record("dev2@example.org", "192.0.2.1"));

        // 2. Per-IP limit (10 per 15 mins)
        // 192.0.2.1 already made 2 requests above (dev@example.org and dev2@example.org)
        for i in 3..=10 {
            assert!(limiter.check_and_record(&format!("user{}@example.org", i), "192.0.2.1"));
        }
        // 11th request from 192.0.2.1 fails regardless of address
        assert!(!limiter.check_and_record("user11@example.org", "192.0.2.1"));
        // But another IP can still request
        assert!(limiter.check_and_record("user11@example.org", "192.0.2.99"));

        // 3. Global limit (100 per hour)
        let global_limiter = SignInLinkRateLimiter::new();
        for i in 0..100 {
            assert!(global_limiter.check_and_record(
                &format!("batch{}@example.org", i),
                &format!("198.51.100.{}", i % 250),
            ));
        }
        // 101st request fails globally
        assert!(!global_limiter.check_and_record("overflow@example.org", "198.51.100.254"));
    }

    #[test]
    fn test_sign_in_link_ip_extraction_bounded_maps_and_global_isolation() {
        // Untrusted public peer cannot spoof X-Forwarded-For / X-Real-Ip.
        let public_peer: SocketAddr = "198.51.100.5:43210".parse().unwrap();
        let mut spoofed = axum::http::HeaderMap::new();
        spoofed.insert(
            "x-forwarded-for",
            "203.0.113.9, 198.51.100.99".parse().unwrap(),
        );
        spoofed.insert("x-real-ip", "203.0.113.7".parse().unwrap());
        assert_eq!(
            extract_client_ip(&public_peer, &spoofed),
            Some("198.51.100.5".parse().unwrap())
        );

        // Trusted loopback proxy uses the rightmost valid XFF entry (appended
        // by the proxy), ignoring spoofed leftmost entries.
        let proxy_peer: SocketAddr = "127.0.0.1:43210".parse().unwrap();
        assert_eq!(
            extract_client_ip(&proxy_peer, &spoofed),
            Some("198.51.100.99".parse().unwrap())
        );

        // 150 ineligible per-IP checks do not touch the 100/hr global outbound
        // quota, so a legitimate eligible user still succeeds.
        let limiter = SignInLinkRateLimiter::new();
        for i in 0..150 {
            assert!(limiter.check_and_record_ip(&format!("203.0.113.{}", i % 250)));
        }
        assert!(limiter.check_and_record_outbound("maintainer@example.org"));

        // Overlong emails are rejected without allocating a map entry.
        let huge = format!("{}@example.org", "a".repeat(SIGN_IN_MAX_EMAIL_LEN));
        assert!(!limiter.check_and_record_outbound(&huge));
        assert!(!limiter.check_and_record(&huge, "203.0.113.250"));

        // Map sizes stay bounded by SIGN_IN_MAX_TRACKED_IPS / ADDRESSES.
        let bounded = SignInLinkRateLimiter::new();
        for i in 0..(SIGN_IN_MAX_TRACKED_IPS + 25) {
            assert!(bounded.check_and_record_ip(&format!(
                "10.{}.{}.{}",
                (i >> 16) & 255,
                (i >> 8) & 255,
                i & 255
            )));
        }
        assert!(bounded.lock_state().per_ip.len() <= SIGN_IN_MAX_TRACKED_IPS);
    }

    #[tokio::test]
    async fn test_request_link_rate_limiting_suppresses_mail_but_returns_200() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(587),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "sashiko@sashiko.dev".to_string(),
            reply_to: None,
            dry_run: false,
        });
        settings.server.jwt_secret = Some("test_jwt_secret_12345678901234567890".to_string());
        settings.server.testing_mode = false;
        settings.server.public_base_url = Some("https://sashiko.dev".to_string());
        settings
            .server
            .acl
            .bug_reporters
            .push("maintainer@example.org".to_string());

        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = tokio::sync::mpsc::channel(10);
        let app = build_router(
            Arc::new(settings),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                smtp_enabled: true,
                ..Default::default()
            },
        );

        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();

        // 3 allowed requests within 15 minutes
        for _ in 0..3 {
            let res = client
                .post(format!("http://{}/api/auth/request-link", addr))
                .json(&serde_json::json!({ "email": "maintainer@example.org" }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200);
        }

        // 4th request exceeds rate limit: still returns 200 OK
        let res_4th = client
            .post(format!("http://{}/api/auth/request-link", addr))
            .json(&serde_json::json!({ "email": "maintainer@example.org" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_4th.status(), 200);

        // Verify exactly 3 emails were queued, not 4
        let mut queued_count = 0;
        while let Ok(Some(_email)) = db.lock_pending_email().await {
            queued_count += 1;
        }
        assert_eq!(queued_count, 3);
    }

    #[tokio::test]
    async fn test_blocklist_outranks_every_bypass() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let state_with = |testing_mode: bool, allow_all_submit: bool| {
            let mut settings = crate::settings::Settings::new().unwrap();
            settings.server.testing_mode = testing_mode;
            settings.server.acl.admins = vec!["operator@example.org".to_string()];
            // Spelled with stray padding and mixed case to pin the tolerant
            // comparison, since a revocation that a capital letter defeats is
            // not a revocation.
            settings.server.acl.blocklist = vec![" Blocked@Example.ORG ".to_string()];
            let (event_tx, _event_rx) = mpsc::channel(10);
            let (fetch_tx, _fetch_rx) = mpsc::channel(10);
            Arc::new(AppState {
                settings: Arc::new(settings),
                db: db.clone(),
                sender: event_tx,
                fetch_sender: fetch_tx,
                read_only: false,
                forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
                allow_all_submit,
                smtp_enabled: false,
                dry_run: true,
                local_token: None,
                email_worker_heartbeat: None,
                sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
                stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
                stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
                stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
                messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
                patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
                patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
                messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
                bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
                pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
                stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
                stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
                stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
                project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
                stats_api: StatsApiResources::new(),
            })
        };

        let blocked = crate::auth::AuthUser::new("blocked@example.org");
        let operator = crate::auth::AuthUser::new("operator@example.org");
        let headers = axum::http::HeaderMap::new();

        for (testing_mode, allow_all_submit) in [(true, false), (false, true), (true, true)] {
            let state = state_with(testing_mode, allow_all_submit);
            assert!(
                !is_authorized(
                    &state,
                    &headers,
                    Some(&blocked),
                    crate::settings::Permission::Review
                ),
                "blocklisted caller admitted with testing_mode={} allow_all_submit={}",
                testing_mode,
                allow_all_submit
            );
            assert!(
                is_authorized(
                    &state,
                    &headers,
                    Some(&operator),
                    crate::settings::Permission::Review
                ),
                "bypass stopped working for everyone else"
            );
        }
    }

    #[tokio::test]
    async fn test_loopback_grants_nothing_without_the_token() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let state_with = |local_token: Option<crate::auth::LocalToken>| {
            let mut settings = crate::settings::Settings::new().unwrap();
            settings.server.testing_mode = false;
            let (event_tx, _event_rx) = mpsc::channel(10);
            let (fetch_tx, _fetch_rx) = mpsc::channel(10);
            Arc::new(AppState {
                settings: Arc::new(settings),
                db: db.clone(),
                sender: event_tx,
                fetch_sender: fetch_tx,
                read_only: false,
                forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
                allow_all_submit: false,
                smtp_enabled: false,
                dry_run: true,
                local_token,
                email_worker_heartbeat: None,
                sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
                stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
                stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
                stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
                messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
                patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
                patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
                messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
                bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
                pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
                stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
                stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
                stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
                project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
                stats_api: StatsApiResources::new(),
            })
        };

        let token = crate::auth::LocalToken::generate().unwrap();
        let bare = axum::http::HeaderMap::new();

        let mut presented = axum::http::HeaderMap::new();
        presented.insert(
            "authorization",
            format!("Bearer {}", token.secret()).parse().unwrap(),
        );

        // The dangerous shape: a reverse proxy that forwards no markers makes
        // every remote request look exactly like a local one, so arriving on
        // loopback buys nothing at all.
        assert!(
            !is_authorized(
                &state_with(None),
                &bare,
                None,
                crate::settings::Permission::Review
            ),
            "a request was authorized for its source address"
        );

        // Holding the token is the whole of the claim, so failing to present
        // one the server did publish is no different.
        assert!(
            !is_authorized(
                &state_with(Some(token.clone())),
                &bare,
                None,
                crate::settings::Permission::Review
            ),
            "a caller that presented nothing was admitted"
        );

        assert!(
            is_authorized(
                &state_with(Some(token.clone())),
                &presented,
                None,
                crate::settings::Permission::Review
            ),
            "the token was refused"
        );

        // Proxy markers used to veto the old bypass. They are irrelevant now:
        // what the caller can present does not change with the route it took.
        let mut forwarded = presented.clone();
        forwarded.insert("x-forwarded-for", "203.0.113.195".parse().unwrap());
        assert!(
            is_authorized(
                &state_with(Some(token)),
                &forwarded,
                None,
                crate::settings::Permission::Review
            ),
            "a header a caller controls changed the answer"
        );
    }

    #[tokio::test]
    async fn bug_evidence_excludes_inaccessible_family_members() {
        let db = Arc::new(
            Database::new(&crate::settings::DatabaseSettings {
                url: ":memory:".into(),
                token: String::new(),
            })
            .await
            .unwrap(),
        );
        db.migrate().await.unwrap();
        let mut ids = Vec::new();
        for (name, section) in [
            ("canonical", "SECTION A"),
            ("hidden", "SECTION B"),
            ("sibling", "SECTION A"),
        ] {
            let bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
                "bugid": name, "title": format!("{name} title"), "reporter": format!("{name}@example.org"),
                "subsystems": [{"name": section, "source": "maintainers_section"}]
            })).unwrap();
            let id = db.create_bug(&bug).await.unwrap();
            for kind in ["report", "comment", "candidate"] {
                db.add_bug_enrichment(
                    id,
                    &crate::db::NewBugEnrichment {
                        kind: kind.into(),
                        content: Some(format!("{name} {kind} confidential content")),
                        model: Some(format!("{name}-model")),
                        tool: format!("{name}-tool"),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            }
            ids.push(id);
        }
        db.add_bug_enrichment(
            ids[0],
            &crate::db::NewBugEnrichment {
                kind: "deduplication".into(),
                content: Some("Deduplication Check completed".into()),
                data_json: Some(serde_json::json!({
                    "stage_id": "deduplication",
                    "stage_title": "Deduplication Check"
                })),
                tool: "sashiko:linux_bug".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for &id in &ids[1..] {
            db.mark_bug_as_duplicate(crate::db::MarkDuplicateBugParams {
                ephemeral_id: id,
                canonical_id: ids[0],
                reasoning: "same defect as canonical",
                ..Default::default()
            })
            .await
            .unwrap();
        }
        // Attach a reproducer to the hidden duplicate (SECTION B) and a
        // proposed fix to the accessible sibling duplicate (SECTION A).
        db.add_bug_enrichment(
            ids[1],
            &crate::db::NewBugEnrichment {
                kind: "reproducer".into(),
                tool: "hidden-repro".into(),
                content: Some("hidden reproducer payload".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.add_bug_enrichment(
            ids[2],
            &crate::db::NewBugEnrichment {
                kind: "proposed_fix".into(),
                tool: "sibling-fix".into(),
                content: Some("sibling proposed patch".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let settings = Arc::new(crate::settings::Settings::new().unwrap());
        let (sender, _) = mpsc::channel(1);
        let (fetch_sender, _) = mpsc::channel(1);
        let state = Arc::new(AppState {
            settings,
            db,
            sender,
            fetch_sender,
            read_only: false,
            allow_all_submit: false,
            smtp_enabled: false,
            dry_run: true,
            forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
            sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
            stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
            stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
            stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
            messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
            pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
            stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
            project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
            stats_api: StatsApiResources::new(),
            local_token: None,
            email_worker_heartbeat: None,
        });
        let index = crate::maintainers::MaintainersIndex::from_reader(
            b"Maintainers List\n================\n\nSECTION A\nM:\tAlice <a@example.org>\nF:\ta/\n\nSECTION B\nM:\tBob <b@example.org>\nF:\tb/\n".as_slice()
        ).unwrap();
        let acl = crate::settings::AclSettings {
            admins: vec!["operator@example.org".into()],
            ..Default::default()
        };
        // Exercise the canonical, a sibling duplicate, and a duplicate whose
        // canonical bug is invisible. Resolve locally to avoid global test state.
        for (email, id, count, excluded) in [
            ("a@example.org", ids[0], 2, vec!["hidden"]),
            ("a@example.org", ids[2], 2, vec!["hidden"]),
            ("b@example.org", ids[1], 1, vec!["canonical", "sibling"]),
            ("operator@example.org", ids[0], 3, vec![]),
        ] {
            let principal = Principal::resolve(email, &acl, Some(&index));
            let Json(body) = get_bug(
                OptionalPrincipal(principal.clone()),
                State(state.clone()),
                Query(BugQuery {
                    id: Some(id),
                    bugid: None,
                    slug: None,
                }),
            )
            .await
            .unwrap();
            assert_eq!(body["evidence"]["count"], count);
            let evidence = body["evidence"].to_string();
            for name in &excluded {
                assert!(
                    !evidence.contains(name),
                    "{email} learned about {name}: {evidence}"
                );
            }
            let md_resp = get_bug_markdown(
                OptionalPrincipal(principal.clone()),
                State(state.clone()),
                axum::http::HeaderMap::new(),
                Query(BugQuery {
                    id: Some(id),
                    bugid: None,
                    slug: None,
                }),
            )
            .await
            .unwrap();
            let md_bytes = axum::body::to_bytes(md_resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let md_str = String::from_utf8(md_bytes.to_vec()).unwrap();
            for name in &excluded {
                assert!(
                    !md_str.contains(name),
                    "{email} learned about {name} from markdown: {md_str}"
                );
            }
            assert!(!md_str.contains("candidate confidential content"));

            if email == "a@example.org" && id == ids[0] {
                assert_eq!(body["has_proposed_fix"], true);
                assert_eq!(body["has_reproducer"], false);
                let flags = resolve_bug_attachment_flags(&state, &principal, &[ids[0]])
                    .await
                    .unwrap();
                assert!(flags[&ids[0]].has_proposed_fix);
                assert!(!flags[&ids[0]].has_reproducer);
                assert!(evidence.contains("Deduplication Check completed"));
                let Json(enrichments) = get_bug_enrichments(
                    principal.clone(),
                    State(state.clone()),
                    Query(BugQuery {
                        id: Some(id),
                        bugid: None,
                        slug: None,
                    }),
                )
                .await
                .unwrap();
                assert!(
                    enrichments
                        .to_string()
                        .contains("Deduplication Check completed")
                );
            }
            if email == "b@example.org" {
                assert!(body.get("duplicate_of_id").is_none());
                assert!(body.get("duplicate_of").is_none());
                assert!(!evidence.contains("hidden candidate confidential content"));

                let Json(enrichments) = get_bug_enrichments(
                    principal.clone(),
                    State(state.clone()),
                    Query(BugQuery {
                        id: Some(id),
                        bugid: None,
                        slug: None,
                    }),
                )
                .await
                .unwrap();
                let enrichments_str = enrichments.to_string();
                assert!(!enrichments_str.contains("canonical"));
                assert!(!enrichments_str.contains("hidden candidate confidential content"));
                let items = enrichments.as_array().unwrap();
                let audit_dup = items
                    .iter()
                    .find(|e| e["kind"] == "audit" && e["data_json"]["field"] == "duplicate_of_id")
                    .expect("expected duplicate_of_id audit enrichment");
                assert_eq!(audit_dup["content"], "Duplicate relationship updated");
                assert_eq!(
                    audit_dup["data_json"],
                    serde_json::json!({ "field": "duplicate_of_id" })
                );
                let dedup = items
                    .iter()
                    .find(|e| e["kind"] == "deduplication")
                    .expect("expected deduplication enrichment");
                assert_eq!(dedup["content"], "Matched an existing bug");
                assert!(dedup["data_json"].is_null());
            }
            if email == "operator@example.org" {
                assert_eq!(body["has_proposed_fix"], true);
                assert_eq!(body["has_reproducer"], true);
                let flags = resolve_bug_attachment_flags(&state, &principal, &[ids[0]])
                    .await
                    .unwrap();
                assert!(flags[&ids[0]].has_proposed_fix);
                assert!(flags[&ids[0]].has_reproducer);
                assert!(evidence.contains("hidden comment confidential content"));
                assert!(evidence.contains("hidden-model"));
                assert!(evidence.contains("same defect as canonical"));
            }
        }

        // Anonymous capability read by bugid sees only that single bug's own
        // evidence and never learns about its canonical or duplicate siblings.
        for (bugid, excluded) in [
            ("canonical", vec!["hidden", "sibling"]),
            ("hidden", vec!["canonical", "sibling"]),
        ] {
            let Json(body) = get_bug(
                OptionalPrincipal(Principal::anonymous()),
                State(state.clone()),
                Query(BugQuery {
                    id: None,
                    bugid: Some(bugid.into()),
                    slug: None,
                }),
            )
            .await
            .unwrap();
            assert_eq!(body["bugid"], bugid);
            assert_eq!(body["can_comment"], false);
            assert_eq!(body["can_manage"], false);
            assert_eq!(body["evidence"]["count"], 1);
            let evidence = body["evidence"].to_string();
            assert!(evidence.contains(&format!("{bugid} comment confidential content")));
            assert!(!evidence.contains(&format!("{bugid} candidate confidential content")));
            for name in excluded {
                assert!(
                    !evidence.contains(name),
                    "anonymous bugid lookup for {bugid} leaked {name}: {evidence}"
                );
            }
            assert!(body["duplicate_of_id"].is_null());
            assert!(body.get("duplicate_of").is_none());
            if let Some(dups) = body.get("duplicates").and_then(|d| d.as_array()) {
                assert!(dups.is_empty());
            }
        }

        // Re-parenting `hidden` (SECTION B) from `canonical` (SECTION A) to a
        // readable SECTION B bug must still redact the historical audit and
        // deduplication enrichments for `b@example.org`.
        let b_canon_spec: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "b-canon", "title": "b-canon title", "reporter": "b@example.org",
            "subsystems": [{"name": "SECTION B", "source": "maintainers_section"}]
        }))
        .unwrap();
        let b_canon_id = state.db.create_bug(&b_canon_spec).await.unwrap();
        state
            .db
            .mark_bug_as_duplicate(crate::db::MarkDuplicateBugParams {
                ephemeral_id: ids[1],
                canonical_id: b_canon_id,
                reasoning: "re-parented to b-canon",
                ..Default::default()
            })
            .await
            .unwrap();
        let b_principal = Principal::resolve("b@example.org", &acl, Some(&index));
        let Json(reparented_body) = get_bug(
            OptionalPrincipal(b_principal.clone()),
            State(state.clone()),
            Query(BugQuery {
                id: Some(ids[1]),
                bugid: None,
                slug: None,
            }),
        )
        .await
        .unwrap();
        assert!(
            !reparented_body["evidence"]
                .to_string()
                .contains("canonical")
        );
        let Json(reparented_enrichments) = get_bug_enrichments(
            b_principal,
            State(state.clone()),
            Query(BugQuery {
                id: Some(ids[1]),
                bugid: None,
                slug: None,
            }),
        )
        .await
        .unwrap();
        assert!(!reparented_enrichments.to_string().contains("canonical"));
        for item in reparented_enrichments.as_array().unwrap() {
            if item["kind"] == "audit" && item["data_json"]["field"] == "duplicate_of_id" {
                assert_eq!(
                    item["data_json"],
                    serde_json::json!({ "field": "duplicate_of_id" })
                );
            }
        }
    }

    #[tokio::test]
    async fn test_bug_reads_require_an_authorized_principal() {
        const SECRET: &str = "bug-authz-secret-12345678901234567890";
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let bug_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-authz01".to_string(),
                title: "UAF in btrfs".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 123456,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "BTRFS FILE SYSTEM",
                )],
            })
            .await
            .unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = false;
        settings.server.jwt_secret = Some(SECRET.to_string());
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        settings.server.acl.security = Vec::new();
        settings.server.acl.blocklist = Vec::new();
        settings.server.acl.bug_reporters = Vec::new();
        settings.server.read_only = false;
        let settings = Arc::new(settings);

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings.clone(),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let token = |email: &str| {
            crate::auth::create_token(email, SECRET, Some("session".to_string()), 3600).unwrap()
        };
        let get = |path: String, bearer: Option<String>| {
            let mut req = client.get(format!("http://{}{}", addr, path));
            if let Some(bearer) = bearer {
                req = req.header("Authorization", format!("Bearer {}", bearer));
            }
            req.send()
        };

        // Sequential numeric ID lookups require authentication and subsystem
        // authority.
        let anonymous = get(format!("/api/bug?id={}", bug_id), None).await.unwrap();
        assert_eq!(anonymous.status(), 401);

        let garbage = get(format!("/api/bug?id={}", bug_id), Some("nonsense".into()))
            .await
            .unwrap();
        assert_eq!(garbage.status(), 401);

        let anon_md_id = get(format!("/api/bug/markdown?id={}", bug_id), None)
            .await
            .unwrap();
        assert_eq!(anon_md_id.status(), 401);

        let anon_enrich_id = get(format!("/api/bug/enrichments?id={}", bug_id), None)
            .await
            .unwrap();
        assert_eq!(anon_enrich_id.status(), 401);

        // Authenticated, but maintains nothing and holds no capability. Lookup
        // by sequential ID must be indistinguishable from an absent bug.
        let stranger = token("stranger@example.org");
        let denied = get(format!("/api/bug?id={}", bug_id), Some(stranger.clone()))
            .await
            .unwrap();
        assert_eq!(denied.status(), 404);
        let denied_md_id = get(
            format!("/api/bug/markdown?id={}", bug_id),
            Some(stranger.clone()),
        )
        .await
        .unwrap();
        assert_eq!(denied_md_id.status(), 404);
        let denied_enrich_id = get(
            format!("/api/bug/enrichments?id={}", bug_id),
            Some(stranger.clone()),
        )
        .await
        .unwrap();
        assert_eq!(denied_enrich_id.status(), 404);
        let absent = get("/api/bug?id=999999".to_string(), Some(stranger.clone()))
            .await
            .unwrap();
        assert_eq!(absent.status(), 404);

        // Knowing the bugid or slug grants read-only access on GET /api/bug
        // for both anonymous and unprivileged authenticated callers, while
        // GET /api/bug/enrichments remains gated by Principal authority.
        for bearer in [None, Some(stranger.clone())] {
            for query in ["bugid=linux-authz01", "slug=linux-authz01"] {
                let res = get(format!("/api/bug?{}", query), bearer.clone())
                    .await
                    .unwrap();
                assert_eq!(res.status(), 200);
                let body: serde_json::Value = res.json().await.unwrap();
                assert_eq!(body["bugid"], "linux-authz01");
                assert_eq!(body["can_comment"], false);
                assert_eq!(body["can_manage"], false);
            }
            let enrich_res = get(
                "/api/bug/enrichments?bugid=linux-authz01".to_string(),
                bearer.clone(),
            )
            .await
            .unwrap();
            let expected_enrich_status = if bearer.as_deref() == Some(stranger.as_str()) {
                404
            } else {
                401
            };
            assert_eq!(enrich_res.status(), expected_enrich_status);

            for md_path in [
                "/bug/linux-authz01.md",
                "/api/bug/markdown?bugid=linux-authz01",
                "/api/bug/markdown?slug=linux-authz01",
            ] {
                let md_res = get(md_path.to_string(), bearer.clone()).await.unwrap();
                assert_eq!(md_res.status(), 200, "{} failed capability read", md_path);
                let md_text = md_res.text().await.unwrap();
                assert!(md_text.contains("`linux-authz01`"));
                assert!(md_text.contains("Reported-by:"));
                assert!(md_text.contains("Link:"));
            }
            for missing_md in [
                "/api/bug?bugid=linux-does-not-exist",
                "/bug/linux-does-not-exist.md",
                "/api/bug/markdown?bugid=linux-does-not-exist",
            ] {
                let missing = get(missing_md.to_string(), bearer.clone()).await.unwrap();
                assert_eq!(missing.status(), 404);
            }
        }

        // Presenting an invalid or expired Authorization header is rejected
        // with 401 across public and capability-addressed routes rather than
        // silently downgrading to anonymous.
        let expired_key = jsonwebtoken::EncodingKey::from_secret(SECRET.as_ref()).unwrap();
        let expired = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &crate::auth::Claims {
                sub: "stranger@example.org".to_string(),
                exp: 1,
                iat: Some(1),
                sid: Some("expired-sid-00000000000000000000".to_string()),
                typ: Some("session".to_string()),
                max_bug_access: None,
            },
            &expired_key,
        )
        .unwrap();
        for bad_bearer in ["nonsense".to_string(), expired] {
            for path in [
                "/api/bug?bugid=linux-authz01",
                "/api/bug?slug=linux-authz01",
                "/bug/linux-authz01.md",
                "/bug/linux-authz01",
                "/api/bug/markdown?bugid=linux-authz01",
                "/api/patchsets",
                "/api/messages",
                "/api/config",
                "/api/stats",
            ] {
                let res = get(path.to_string(), Some(bad_bearer.clone()))
                    .await
                    .unwrap();
                assert_eq!(
                    res.status(),
                    401,
                    "{} accepted invalid Authorization header",
                    path
                );
            }
        }

        // Duplicate Authorization headers are rejected even when one carries a
        // valid token.
        let dup_res = client
            .get(format!("http://{}/api/patchsets", addr))
            .header("Authorization", format!("Bearer {}", stranger))
            .header("Authorization", "Bearer nonsense")
            .send()
            .await
            .unwrap();
        assert_eq!(dup_res.status(), 401);

        // Raw transcript routes remain restricted even when bugid is known.
        for path in ["/api/bug/logs", "/api/bug/raw", "/api/bug/input"] {
            let res = get(format!("{}?id={}", path, bug_id), Some(stranger.clone()))
                .await
                .unwrap();
            assert_eq!(res.status(), 404, "{} leaked to a stranger by id", path);
            let res = get(format!("{}?id={}", path, bug_id), None).await.unwrap();
            assert_eq!(res.status(), 401, "{} served without a session", path);
            let res = get(
                format!("{}?bugid=linux-authz01", path),
                Some(stranger.clone()),
            )
            .await
            .unwrap();
            assert_eq!(
                res.status(),
                404,
                "{} leaked existence to stranger with bugid",
                path
            );
            let res = get(format!("{}?bugid=linux-authz01", path), None)
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                401,
                "{} served by bugid without a session",
                path
            );
        }

        let listing: serde_json::Value = get("/api/bugs".to_string(), Some(stranger.clone()))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listing["total"], 0);
        assert!(listing["items"].as_array().unwrap().is_empty());

        let facets: serde_json::Value =
            get("/api/bugs/subsystems".to_string(), Some(stranger.clone()))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert!(facets.as_array().unwrap().is_empty());

        // The operator sees everything and keeps full management rights by id
        // and by bugid.
        let operator = token("operator@example.org");
        for query in [format!("id={}", bug_id), "bugid=linux-authz01".to_string()] {
            let allowed = get(format!("/api/bug?{}", query), Some(operator.clone()))
                .await
                .unwrap();
            assert_eq!(allowed.status(), 200);
            let body: serde_json::Value = allowed.json().await.unwrap();
            assert_eq!(body["bugid"], "linux-authz01");
            assert_eq!(body["can_comment"], true);
            assert_eq!(body["can_manage"], true);
        }

        let listing: serde_json::Value = get("/api/bugs".to_string(), Some(operator.clone()))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listing["total"], 1);

        // assignee=me resolves to the authenticated caller's email (ignoring
        // ASCII case against the stored assignee).
        let empty_mine: serde_json::Value =
            get("/api/bugs?assignee=me".to_string(), Some(operator.clone()))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
        assert_eq!(empty_mine["total"], 0);

        let assign_res = client
            .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
            .header("Authorization", format!("Bearer {}", operator))
            .json(&serde_json::json!({
                "action": "assign",
                "assignee": "Operator@Example.org"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(assign_res.status(), 200);

        for query in [
            "/api/bugs?assignee=me",
            "/api/bugs?assignee=operator%40example.org",
        ] {
            let mine: serde_json::Value = get(query.to_string(), Some(operator.clone()))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(mine["total"], 1, "failed query {query}");
            assert_eq!(mine["items"][0]["bugid"], "linux-authz01");
        }

        // Mutations are not bypassable from loopback or by knowing bugid.
        let unauthenticated_action = client
            .post(format!("http://{}/api/bug/action?id={}", addr, bug_id))
            .json(&serde_json::json!({"action": "comment", "content": "hello"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated_action.status(), 401);

        let unauthenticated_bugid_action = client
            .post(format!(
                "http://{}/api/bug/action?bugid=linux-authz01",
                addr
            ))
            .json(&serde_json::json!({"action": "comment", "content": "hello"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated_bugid_action.status(), 401);

        let stranger_bugid_action = client
            .post(format!(
                "http://{}/api/bug/action?bugid=linux-authz01",
                addr
            ))
            .header("Authorization", format!("Bearer {}", stranger))
            .json(&serde_json::json!({"action": "comment", "content": "hello"}))
            .send()
            .await
            .unwrap();
        assert_eq!(stranger_bugid_action.status(), 404);

        // Filing a bug spends money, so it needs the create capability. The
        // principal is resolved before the body is, so an anonymous caller is
        // turned away without the payload being looked at.
        let analyze = |bearer: Option<String>| {
            let mut req = client
                .post(format!("http://{}/api/bug/analyze", addr))
                .json(&serde_json::json!({
                    "problem": "a use after free",
                    "reasoning": "the pointer outlives the allocation",
                    "source_files": [],
                }));
            if let Some(bearer) = bearer {
                req = req.header("Authorization", format!("Bearer {}", bearer));
            }
            req.send()
        };

        let unauthenticated_analyze = analyze(None).await.unwrap();
        assert_eq!(unauthenticated_analyze.status(), 401);

        // A session alone is not enough, and the refusal happens before any
        // provider is built.
        let denied_analyze = analyze(Some(stranger)).await.unwrap();
        assert_eq!(denied_analyze.status(), 403);
        assert_eq!(
            denied_analyze.text().await.unwrap(),
            "You don't have permissions to file bugs."
        );

        // When linux_bug.enabled is false (the default), /api/config reports
        // bugs_enabled: false and /api/bug/analyze refuses even an admin.
        let cfg: serde_json::Value = get("/api/config".into(), None)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cfg["bugs_enabled"], false);

        let disabled_analyze = analyze(Some(token("operator@example.org"))).await.unwrap();
        assert_eq!(disabled_analyze.status(), 404);
        assert_eq!(
            disabled_analyze.text().await.unwrap(),
            "Linux bug tracking is disabled on this server."
        );
    }

    #[tokio::test]
    async fn comment_types_and_reproducer_login_gating() {
        const SECRET: &str = "bug-repro-test-key-12345678901234567890";
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let bug_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-repro01".to_string(),
                title: "resource leak in widget_close()".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::New,
                pipeline_state: crate::db::BugPipelineState::Pending,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 123456,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "NETWORKING [GENERAL]",
                )],
            })
            .await
            .unwrap();
        db.add_bug_enrichment(
            bug_id,
            &crate::db::NewBugEnrichment {
                kind: "testcase".into(),
                tool: "ci".into(),
                content: Some("TESTCASE_FIXTURE_MARKER".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        db.add_bug_enrichment(
            bug_id,
            &crate::db::NewBugEnrichment {
                kind: "poc".into(),
                tool: "manual".into(),
                content: Some("MINIMAL_REPRO_MARKER".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let merged_fix_bug_id = db
            .create_bug(&crate::db::NewBug {
                bugid: "linux-merged-fix".to_string(),
                title: "already fixed upstream issue".to_string(),
                lifecycle_status: crate::db::BugLifecycleStatus::Fixed,
                pipeline_state: crate::db::BugPipelineState::Succeeded,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 123457,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "NETWORKING [GENERAL]",
                )],
            })
            .await
            .unwrap();
        db.add_bug_enrichment(
            merged_fix_bug_id,
            &crate::db::NewBugEnrichment {
                kind: "fix_candidate".into(),
                tool: "sashiko:linux_bug:fix_check".into(),
                content: Some("Fixed upstream".into()),
                data_json: Some(serde_json::json!({
                    "status": "merged",
                    "commit_sha": "deadbeef1234"
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = false;
        settings.server.jwt_secret = Some(SECRET.to_string());
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        settings.server.read_only = false;
        let settings = Arc::new(settings);

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings,
            db,
            event_tx,
            fetch_tx,
            ServerOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let operator_tok =
            crate::auth::create_token("operator@example.org", SECRET, Some("session".into()), 3600)
                .unwrap();
        let stranger_tok =
            crate::auth::create_token("stranger@example.org", SECRET, Some("session".into()), 3600)
                .unwrap();

        // Operator attaches default comment, proposed_fix, and reproducer comments.
        for (payload, expected_kind) in [
            (
                serde_json::json!({"action": "comment", "content": "PLAIN_COMMENT_TEXT"}),
                "comment",
            ),
            (
                serde_json::json!({"action": "comment", "kind": "proposed_fix", "content": "PROPOSED_FIX_PATCH_TEXT"}),
                "proposed_fix",
            ),
            (
                serde_json::json!({"action": "comment", "kind": "reproducer", "content": "REPRODUCER_FIXTURE_MARKER"}),
                "reproducer",
            ),
        ] {
            let res = client
                .post(format!(
                    "http://{}/api/bug/action?bugid=linux-repro01",
                    addr
                ))
                .header("Authorization", format!("Bearer {}", operator_tok))
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200, "failed posting {expected_kind}");
        }

        // Verify invalid comment kind is rejected.
        let invalid_kind = client
            .post(format!(
                "http://{}/api/bug/action?bugid=linux-repro01",
                addr
            ))
            .header("Authorization", format!("Bearer {}", operator_tok))
            .json(&serde_json::json!({"action": "comment", "kind": "unknown_kind", "content": "x"}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_kind.status(), 422);

        // Anonymous direct-UUID capability reads see comment and proposed_fix,
        // but must NEVER see reproducer/testcase/poc entries, while an invalid
        // Authorization header is rejected with 401.
        {
            let resp = client
                .get(format!("http://{}/api/bug?bugid=linux-repro01", addr))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body["has_proposed_fix"], true);
            assert_eq!(body["has_reproducer"], false);
            let activity_str = body["evidence"]["activity"].to_string();
            assert!(activity_str.contains("PLAIN_COMMENT_TEXT"));
            assert!(activity_str.contains("PROPOSED_FIX_PATCH_TEXT"));
            assert!(!activity_str.contains("REPRODUCER_FIXTURE_MARKER"));
            assert!(!activity_str.contains("TESTCASE_FIXTURE_MARKER"));
            assert!(!activity_str.contains("MINIMAL_REPRO_MARKER"));

            let md = client
                .get(format!("http://{}/bug/linux-repro01.md", addr))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(md.contains("PLAIN_COMMENT_TEXT"));
            assert!(md.contains("PROPOSED_FIX_PATCH_TEXT"));
            assert!(!md.contains("REPRODUCER_FIXTURE_MARKER"));
            assert!(!md.contains("TESTCASE_FIXTURE_MARKER"));
            assert!(!md.contains("MINIMAL_REPRO_MARKER"));

            for bad_url in [
                format!("http://{}/api/bug?bugid=linux-repro01", addr),
                format!("http://{}/bug/linux-repro01.md", addr),
            ] {
                let bad_resp = client
                    .get(bad_url)
                    .header("Authorization", "Bearer nonsense")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(bad_resp.status(), 401);
            }
        }

        // Logged-in users (both direct-UUID capability reader and operator) DO see reproducers.
        for tok in [&stranger_tok, &operator_tok] {
            let body: serde_json::Value = client
                .get(format!("http://{}/api/bug?bugid=linux-repro01", addr))
                .header("Authorization", format!("Bearer {}", tok))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(body["has_proposed_fix"], true);
            assert_eq!(body["has_reproducer"], true);
            let activity_str = body["evidence"]["activity"].to_string();
            assert!(activity_str.contains("PLAIN_COMMENT_TEXT"));
            assert!(activity_str.contains("PROPOSED_FIX_PATCH_TEXT"));
            assert!(activity_str.contains("REPRODUCER_FIXTURE_MARKER"));
            assert!(activity_str.contains("TESTCASE_FIXTURE_MARKER"));
            assert!(activity_str.contains("MINIMAL_REPRO_MARKER"));

            let md = client
                .get(format!("http://{}/bug/linux-repro01", addr) + ".md")
                .header("Authorization", format!("Bearer {}", tok))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(md.contains("REPRODUCER_FIXTURE_MARKER"));
        }

        // Bugs list surfaces attachment flags while keeping merged fix_candidate
        // enrichments distinct from proposed_fix attachments.
        let list_body: serde_json::Value = client
            .get(format!("http://{}/api/bugs", addr))
            .header("Authorization", format!("Bearer {}", operator_tok))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let items = list_body["items"].as_array().unwrap();
        let repro_item = items
            .iter()
            .find(|item| item["bugid"] == "linux-repro01")
            .expect("expected linux-repro01 in bugs list");
        assert_eq!(repro_item["has_reproducer"], true);
        assert_eq!(repro_item["has_proposed_fix"], true);
        let merged_item = items
            .iter()
            .find(|item| item["bugid"] == "linux-merged-fix")
            .expect("expected linux-merged-fix in bugs list");
        assert_eq!(merged_item["has_reproducer"], false);
        assert_eq!(merged_item["has_proposed_fix"], false);
    }

    #[test]
    fn test_is_sign_in_eligible_checks_maintainers_and_blocklist() {
        let maintainers_text = r#"
Maintainers List
===================

BTRFS FILE SYSTEM
M:	Chris Mason <clm@fb.com>
S:	Maintained
F:	fs/btrfs/

NETWORKING [GENERAL]
M:	David S. Miller <davem@davemloft.net>
S:	Maintained
F:	net/
"#;
        let index =
            crate::maintainers::MaintainersIndex::from_reader(maintainers_text.as_bytes()).unwrap();
        let acl = crate::settings::AclSettings {
            admins: vec!["operator@example.org".to_string()],
            blocklist: vec!["clm@fb.com".to_string()],
            ..Default::default()
        };

        // Subsystem maintainer in MAINTAINERS (not in Settings.toml ACL) can sign in.
        assert!(is_sign_in_eligible(
            "davem@davemloft.net",
            &acl,
            Some(&index)
        ));
        assert!(is_sign_in_eligible(
            "  DAVEM@davemloft.net ",
            &acl,
            Some(&index)
        ));

        // Blocklist revokes sign-in even for a maintainer listed in MAINTAINERS.
        assert!(!is_sign_in_eligible("clm@fb.com", &acl, Some(&index)));

        // Configured operator can sign in even without a MAINTAINERS index.
        assert!(is_sign_in_eligible("operator@example.org", &acl, None));

        // Unknown address cannot sign in.
        assert!(!is_sign_in_eligible(
            "stranger@example.org",
            &acl,
            Some(&index)
        ));

        // bugs_access.toml `read` and `read_write` grantees become sign-in
        // eligible, while a maintainer removed by `replace_emails` loses
        // eligibility.
        let mut with_grants = index;
        with_grants.set_bugs_access(vec![
            crate::bugs_access::RawAccessGrant {
                section: Some("BTRFS FILE SYSTEM".into()),
                read: vec!["btrfs-reader@example.org".into()],
                ..Default::default()
            },
            crate::bugs_access::RawAccessGrant {
                section: Some("NETWORKING [GENERAL]".into()),
                replace_emails: true,
                read_write: vec!["net-delegate@example.org".into()],
                ..Default::default()
            },
        ]);
        assert!(is_sign_in_eligible(
            "btrfs-reader@example.org",
            &acl,
            Some(&with_grants)
        ));
        assert!(is_sign_in_eligible(
            "net-delegate@example.org",
            &acl,
            Some(&with_grants)
        ));
        assert!(!is_sign_in_eligible(
            "davem@davemloft.net",
            &acl,
            Some(&with_grants)
        ));
    }

    #[tokio::test]
    async fn test_assignee_sign_in_eligibility_and_triage_access() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.jwt_secret = Some("test-jwt-secret-assignee".to_string());
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        settings.server.acl.blocklist = vec!["blocked@example.org".to_string()];
        settings.server.read_only = false;
        settings.smtp = Some(crate::settings::SmtpSettings {
            transport: crate::settings::MailTransport::Smtp,
            server: Some("smtp.example.org".to_string()),
            port: Some(587),
            username: None,
            password: None,
            sendmail_path: None,
            sender_address: "Sashiko <sashiko@sashiko.dev>".to_string(),
            reply_to: None,
            dry_run: false,
        });
        let settings = Arc::new(settings);
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();

        let maintainers = crate::maintainers::MaintainersIndex::from_reader(
            "\
Maintainers List
===================

CUSTOM SUBSYSTEM
L:\tcustom-list@example.org (open list)
F:\tdrivers/custom/
"
            .as_bytes(),
        )
        .unwrap();

        let mut assigned_bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "linux-assign-1",
            "title": "assigned mm bug"
        }))
        .unwrap();
        assigned_bug.subsystems = vec![crate::db::AttributedSubsystem::from_maintainers(
            "MEMORY MAPPING",
        )];
        let assigned_id = db.create_bug(&assigned_bug).await.unwrap();

        let mut other_bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "linux-assign-2",
            "title": "unassigned mm bug"
        }))
        .unwrap();
        other_bug.subsystems = vec![crate::db::AttributedSubsystem::from_maintainers(
            "MEMORY MAPPING",
        )];
        let other_id = db.create_bug(&other_bug).await.unwrap();

        let acl = &settings.server.acl;
        let smtp = settings.smtp.as_ref();
        assert!(
            !is_sign_in_eligible_for_request("ljs@kernel.org", acl, smtp, Some(&maintainers), &db)
                .await
        );

        // Assigning a bug makes a deliverable individual email sign-in eligible,
        // while blocklisted, mailing-list, sender, and non-plain addresses stay
        // ineligible even when stored in bugs.assignee.
        db.assign_bug(assigned_id, Some("ljs@kernel.org"), None, None)
            .await
            .unwrap();
        assert!(
            is_sign_in_eligible_for_request("LJS@kernel.org", acl, smtp, Some(&maintainers), &db)
                .await
        );
        for rejected in [
            "blocked@example.org",
            "kvmarm@lists.linux.dev",
            "linux-mm@kvack.org",
            "custom-list@example.org",
            "sashiko@sashiko.dev",
            "x<y@example.com>@example.org",
        ] {
            db.assign_bug(other_id, Some(rejected), None, None)
                .await
                .unwrap();
            assert!(
                !is_sign_in_eligible_for_request(rejected, acl, smtp, Some(&maintainers), &db)
                    .await,
                "assignee {rejected} must not be eligible for sign-in links"
            );
        }
        db.assign_bug(other_id, Some("blocked@example.org"), None, None)
            .await
            .unwrap();

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings.clone(),
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let ljs_token = crate::auth::create_token(
            "ljs@kernel.org",
            "test-jwt-secret-assignee",
            Some("session".to_string()),
            3600,
        )
        .unwrap();

        // Assignee gets can_comment + can_manage on the assigned bug via slug.
        let view = client
            .get(format!("http://{addr}/api/bug?slug=linux-assign-1"))
            .bearer_auth(&ljs_token)
            .send()
            .await
            .unwrap();
        assert_eq!(view.status(), 200);
        let view_body: serde_json::Value = view.json().await.unwrap();
        assert_eq!(view_body["can_comment"], true);
        assert_eq!(view_body["can_manage"], true);

        // Assignee sees only their assigned bug in /api/bugs?assignee=me.
        let list: serde_json::Value = client
            .get(format!("http://{addr}/api/bugs?assignee=me"))
            .bearer_auth(&ljs_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list["total"], 1);
        assert_eq!(list["items"][0]["bugid"], "linux-assign-1");

        // Assignee can dismiss their assigned bug, but cannot touch an unrelated bug.
        let dismiss = client
            .post(format!("http://{addr}/api/bug/action?slug=linux-assign-1"))
            .bearer_auth(&ljs_token)
            .json(&serde_json::json!({
                "action": "dismiss",
                "reason": "Not a bug"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(dismiss.status(), 200);

        let forbidden = client
            .post(format!("http://{addr}/api/bug/action?slug=linux-assign-2"))
            .bearer_auth(&ljs_token)
            .json(&serde_json::json!({
                "action": "comment",
                "content": "nope"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(forbidden.status(), 404);

        // End-to-end request-link: assigning to a mailing list or non-plain
        // address must never queue a sign-in bearer token, while a real
        // individual assignee gets one.
        for rejected in ["kvmarm@lists.linux.dev", "x<y@example.com>@example.org"] {
            db.assign_bug(other_id, Some(rejected), None, None)
                .await
                .unwrap();
            let res = client
                .post(format!("http://{addr}/api/auth/request-link"))
                .json(&serde_json::json!({ "email": rejected }))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200);
        }
        assert!(db.lock_pending_email().await.unwrap().is_none());

        let ok_link = client
            .post(format!("http://{addr}/api/auth/request-link"))
            .json(&serde_json::json!({ "email": "ljs@kernel.org" }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_link.status(), 200);
        let queued = db
            .lock_pending_email()
            .await
            .unwrap()
            .expect("individual assignee receives sign-in link");
        assert_eq!(queued.kind, crate::db::EmailKind::SignInLink);
        assert_eq!(queued.to_addresses, r#"["ljs@kernel.org"]"#);
        db.mark_email_sent(queued.id).await.unwrap();

        // Unassigning revokes sign-in eligibility and bug access.
        db.assign_bug(assigned_id, None, None, None).await.unwrap();
        assert!(
            !is_sign_in_eligible_for_request("ljs@kernel.org", acl, smtp, Some(&maintainers), &db)
                .await
        );
        let revoked = client
            .post(format!("http://{addr}/api/bug/action?slug=linux-assign-1"))
            .bearer_auth(&ljs_token)
            .json(&serde_json::json!({
                "action": "comment",
                "content": "after unassign"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(revoked.status(), 404);

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_public_review_endpoints_redact_private_preexisting_bugs_and_logs() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.jwt_secret = Some("test-jwt-secret-redact".to_string());
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        let settings = Arc::new(settings);
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();

        let secret_bugid = "linux-00000000-0000-0000-0000-000000000042";
        let secret_premise = "Unpublished nodeinfo lifetime premise";
        let mut output_raw = serde_json::json!({
            "findings": [
                {"id": "VF2", "description": "Patch-introduced null deref", "severity": "High", "preexisting": false}
            ],
            "concerns": [
                {"id": "VF1", "description": "Private pre-existing UAF", "preexisting": true, "bugid": secret_bugid},
                {"id": "C99", "description": "Patch concern", "preexisting": false}
            ],
            "related_preexisting_dismissed": [
                {
                    "bug_id": 1,
                    "bugid": secret_bugid,
                    "description": "Secret SecuritySensitive bug",
                    "security_sensitivity": "SecuritySensitive",
                    "security_reasoning": "Exploitable by unprivileged user"
                }
            ],
            "review_map": {
                "stages": [
                    {"name": "goal", "skipped": false},
                    {"name": "related-preexisting-selection", "skipped": false}
                ],
                "raw_concerns": [
                    {"id": "C1", "description": "Private raw concern", "preexisting": true, "bugid": secret_bugid},
                    {"id": "C2", "description": "Reclassified upstream raw concern", "preexisting": false},
                    {"id": "C3", "description": "Public raw concern", "preexisting": false}
                ],
                "raw_dismissed_concerns": [
                    {"id": "D1", "description": "Private dismissed concern", "preexisting": true}
                ],
                "deduplicated_clusters": [
                    {
                        "id": "G1",
                        "source_ids": ["C2"],
                        "concerns": [
                            {"id": "C2", "description": "Reclassified cluster concern", "preexisting": false}
                        ]
                    },
                    {
                        "id": "G2",
                        "source_ids": ["C3"],
                        "concerns": [
                            {"id": "C3", "description": "Public cluster concern", "preexisting": false}
                        ]
                    }
                ],
                "verification": {
                    "findings": [
                        {"id": "VF1", "source_ids": ["C2"], "cluster_ids": ["G1"], "problem": "Private verified finding", "preexisting": true},
                        {"id": "VF2", "source_ids": ["C3"], "cluster_ids": ["G2"], "problem": "Public verified finding", "preexisting": false}
                    ],
                    "inconclusive_concerns": [
                        {"id": "H1", "problem": "Private inconclusive concern", "preexisting": true}
                    ],
                    "dismissed_concerns": [
                        {"id": "VD1", "problem": "Private verification dismissal", "preexisting": true}
                    ]
                },
                "post_verification": {
                    "findings": [
                        {"id": "PVF1", "problem": "Private post-verification finding", "preexisting": true}
                    ],
                    "dismissed_concerns": [
                        {"id": "PVD1", "problem": "Private post-verification dismissal", "preexisting": true}
                    ]
                },
                "threads": [
                    {"outcome": "preexisting_concern", "title": "Private thread title", "preexisting": true, "raw_concern_ids": ["C2"], "verification_id": "VF1"},
                    {"outcome": "finding", "title": "Public thread title", "preexisting": false, "raw_concern_ids": ["C3"], "verification_id": "VF2"}
                ]
            }
        });
        let dependent = serde_json::json!({
            "id": "PVF_PRIVATE_EVIDENCE", "problem": secret_premise, "severity": "High", "preexisting": false,
            "source_ids": ["I_PRIVATE_EVIDENCE"], "raw_source_ids": ["C1"], "finding_kind": "false_premise",
            "post_verification_stage": "post-verification-1",
            "premise_context": {"claim": secret_premise, "scope": "private allocation path"},
            "premise_source_ids": [" C1 ", "C3"]
        });
        output_raw["dismissed_concerns"] = serde_json::json!([{
            "id":"PVD_PRIVATE_FIXES", "description":secret_premise,
            "source_ids":["I_PRIVATE_EVIDENCE"]
        }]);
        output_raw["findings"][0]["premise_source_ids"] = serde_json::json!(["C3"]);
        output_raw["review_map"]["verification"]["findings"][1]["premise_source_ids"] =
            serde_json::json!(["C3"]);
        output_raw["review_map"]["threads"][1]["premise_source_ids"] = serde_json::json!(["C3"]);
        output_raw["findings"]
            .as_array_mut()
            .unwrap()
            .push(dependent.clone());
        output_raw["summary"] = serde_json::json!(format!("Public finding; {secret_premise}"));
        output_raw["review_inline"] = serde_json::json!(secret_premise);
        output_raw["review_map"]["post_verification"]["findings"]
            .as_array_mut()
            .unwrap()
            .push(dependent.clone());
        output_raw["review_map"]["verification"]["inconclusive_concerns"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": "I_PRIVATE_EVIDENCE", "source_ids": ["C1"], "preexisting": true,
                "premise_context": dependent["premise_context"], "premise_source_ids": ["C1"]
            }));
        output_raw["review_map"]["threads"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "outcome": "finding", "title": secret_premise, "preexisting": false,
                "post_verification_id": "PVF_PRIVATE_EVIDENCE", "raw_concern_ids": ["C1"],
                "premise_context": dependent["premise_context"], "premise_source_ids": ["C1"]
            }));
        let legacy = serde_json::json!({"problem": secret_premise, "description": secret_premise,
            "preexisting": false, "premise_context": dependent["premise_context"], "premise_source_ids": [" C1 "]});
        // Legacy members may have no owner ID. Drop the cluster as its
        // generated title can repeat evidence from the private member.
        output_raw["review_map"]["deduplicated_clusters"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id":"G3", "title":secret_premise, "source_ids":["C3"],
                "dismissed_concerns":[legacy]
            }));
        for key in [
            "post_verification_findings",
            "inconclusive_concerns",
            "post_verification_dismissed",
        ] {
            output_raw["review_map"][key] = serde_json::json!([legacy]);
        }
        // Reverse order and a cycle require following private owners to a fixed point.
        let raw = output_raw["review_map"]["raw_concerns"]
            .as_array_mut()
            .unwrap();
        raw.push(
            serde_json::json!({"id": "CHAIN2", "description": secret_premise,
            "premise_source_ids": ["CHAIN1"]}),
        );
        raw.push(
            serde_json::json!({"id": "CHAIN1", "description": secret_premise,
            "premise_source_ids": [" C1 ", "CHAIN2"]}),
        );
        output_raw["findings"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
            "id": "CHAIN_FINDING", "problem": secret_premise, "preexisting": false,
            "premise_source_ids": [" CHAIN2 "]}));
        let output_raw = output_raw.to_string();
        let logs_json = serde_json::json!([
            {
                "role": "user",
                "content": format!("Candidate bugid {secret_bugid}")
            }
        ])
        .to_string();
        // Review 3 simulates a failed/aborted related-preexisting-selection stage
        // where related_preexisting_dismissed is absent and reviews.logs is a
        // production Vec<AiMessage> (no stage key, user message without bugid).
        let output_selection_stage_only = serde_json::json!({
            "findings": [],
            "review_inline": "Public selection inline report",
            "failed_stages": [
                {"stage": "related-preexisting-selection", "error": "timeout"}
            ],
            "review_map": {
                "stages": [
                    {"name": "goal", "skipped": false},
                    {"name": "related-preexisting-selection", "skipped": false}
                ]
            }
        })
        .to_string();
        let selection_only_logs = serde_json::json!([
            {
                "role": "system",
                "content": "You are a senior Linux kernel maintainer deciding which already-verified pre-existing bugs are worth mentioning"
            },
            {
                "role": "user",
                "content": "# Pick related pre-existing bugs worth telling the author about\n\nCandidates:\n[{\"id\":\"RP1\",\"bug_id\":77,\"description\":\"Unpublished open kernel UAF\"}]"
            }
        ])
        .to_string();

        let tx = db.begin_immediate_transaction().await.unwrap();
        tx.execute(
            "INSERT INTO patchsets (id, slug, status, subject, author, date, total_parts, received_parts)
             VALUES (1, 'qa-patch-1', 'Reviewed', '[PATCH] mm: test', 'Dev <dev@example.org>', 1000, 2, 2),
                    (2, 'qa-clean-2', 'Reviewed', '[PATCH] mm: clean', 'Dev <dev@example.org>', 1001, 1, 1),
                    (3, 'qa-sel-3', 'Reviewed', '[PATCH] mm: sel', 'Dev <dev@example.org>', 1002, 1, 1)",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO messages (message_id, subject, author, date, body)
             VALUES ('<qa-1@example.org>', '[PATCH] mm: test', 'Dev <dev@example.org>', 1000, 'body'),
                    ('<qa-2@example.org>', '[PATCH] mm: clean', 'Dev <dev@example.org>', 1001, 'body'),
                    ('<qa-3@example.org>', '[PATCH] mm: sel', 'Dev <dev@example.org>', 1002, 'body'),
                    ('<qa-4@example.org>', '[PATCH 2/2] mm: sibling', 'Dev <dev@example.org>', 1003, 'body')",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO patches (id, patchset_id, message_id, part_index)
             VALUES (1, 1, '<qa-1@example.org>', 1),
                    (2, 2, '<qa-2@example.org>', 1),
                    (3, 3, '<qa-3@example.org>', 1),
                    (4, 1, '<qa-4@example.org>', 2)",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO ai_interactions (id, provider, model, input_context, output_raw, tokens_in, tokens_out, created_at)
             VALUES ('ai-1', 'test', 'm', 'secret prompt input', ?1, 10, 5, 1000),
                    ('ai-2', 'test', 'm', 'clean prompt input', '{\"findings\":[]}', 10, 5, 1001),
                    ('ai-3', 'test', 'm', 'secret selection input', ?2, 10, 5, 1002)",
            libsql::params![output_raw, output_selection_stage_only],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO reviews (id, patchset_id, patch_id, status, interaction_id, logs, inline_review, created_at)
             VALUES (1, 1, 1, 'Reviewed', 'ai-1', ?1, ?3, 1000),
                    (2, 2, 2, 'Reviewed', 'ai-2', '[{\"role\":\"assistant\",\"content\":\"clean\"}]', 'Clean inline report', 1001),
                    (3, 3, 3, 'Reviewed', 'ai-3', ?2, 'Public selection inline report', 1002),
                    (4, 1, 4, 'Reviewed', 'ai-2', '[]', 'Public sibling inline report', 1003)",
            libsql::params![logs_json, selection_only_logs, secret_premise],
        )
        .await
        .unwrap();
        tx.execute("INSERT INTO bugs (bugid, title, reporter, reported_at, discovered_in_patchset_id, discovered_in_patch_id, created_at, updated_at)
            VALUES (?1, 'Private tracked bug', 'test@example.org', 1000, 1, 1, 1000, 1000)",
            libsql::params![secret_bugid]).await.unwrap();
        tx.commit().await.unwrap();

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(settings, db, event_tx, fetch_tx, ServerOptions::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();

        // Anonymous callers must not receive dismissed related bugs,
        // preexisting:true concerns, bugid slugs, or sensitive logs/inputs.
        for path in [
            "/api/patch?id=qa-patch-1",
            "/api/patchset?id=qa-patch-1",
            "/api/review?id=1",
            "/api/review_log?id=1",
        ] {
            let text = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(!text.contains(secret_bugid), "{path} leaked bugid");
            assert!(
                !text.contains(secret_premise),
                "{path} leaked private premise evidence through a public finding or rendered report"
            );
            assert!(
                !text.contains("related_preexisting_dismissed"),
                "{path} leaked related_preexisting_dismissed"
            );
            assert!(
                !text.contains("SecuritySensitive"),
                "{path} leaked SecuritySensitive"
            );
            assert!(
                !text.contains("Private pre-existing UAF"),
                "{path} leaked preexisting concern"
            );
            assert!(
                !text.contains("Private raw concern"),
                "{path} leaked preexisting raw_concern"
            );
            assert!(
                !text.contains("Reclassified upstream raw concern"),
                "{path} leaked upstream raw_concern reclassified as preexisting"
            );
            assert!(
                !text.contains("Reclassified cluster concern"),
                "{path} leaked deduplicated_clusters item reclassified as preexisting"
            );
            assert!(
                !text.contains("Private verified finding"),
                "{path} leaked review_map.verification.findings preexisting item"
            );
            assert!(
                !text.contains("Private inconclusive concern"),
                "{path} leaked review_map.verification.inconclusive_concerns preexisting item"
            );
            assert!(
                !text.contains("Private verification dismissal"),
                "{path} leaked review_map.verification.dismissed_concerns preexisting item"
            );
            assert!(
                !text.contains("Private post-verification finding"),
                "{path} leaked review_map.post_verification.findings preexisting item"
            );
            assert!(
                !text.contains("Private post-verification dismissal"),
                "{path} leaked review_map.post_verification.dismissed_concerns preexisting item"
            );
            assert!(
                !text.contains("Private thread title"),
                "{path} leaked review_map.threads preexisting item"
            );
            assert!(
                !text.contains("related-preexisting-selection"),
                "{path} leaked related-preexisting stage entry"
            );
            assert!(
                !text.contains("secret prompt input"),
                "{path} leaked sensitive input_context"
            );
            assert!(
                text.contains("Patch-introduced null deref"),
                "{path} must keep non-preexisting patch findings"
            );
            assert!(
                text.contains("Public thread title"),
                "{path} must keep non-preexisting review_map threads"
            );
            assert!(
                text.contains("Public raw concern"),
                "{path} must not privatize other evidence or ordinary source IDs"
            );
        }

        // Review 3: failed/aborted related-preexisting-selection with no
        // related_preexisting_dismissed and standard Vec<AiMessage> logs must
        // still withhold logs and input_context from anonymous callers.
        for path in [
            "/api/patch?id=qa-sel-3",
            "/api/patchset?id=qa-sel-3",
            "/api/review?id=3",
            "/api/review_log?id=3",
        ] {
            let text = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(
                !text.contains("Unpublished open kernel UAF"),
                "{path} leaked related-preexisting-selection candidate log"
            );
            assert!(
                !text.contains("secret selection input"),
                "{path} leaked related-preexisting-selection input_context"
            );
            assert!(
                !text.contains("related-preexisting-selection"),
                "{path} leaked failed/stage related-preexisting-selection metadata"
            );
            assert!(
                text.contains("Public selection inline report"),
                "{path} must preserve the public rendered report"
            );
            if path == "/api/review?id=3" {
                let review: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(review["inline_review"], "Public selection inline report");
            }
        }

        // Operators with global bug visibility still receive full output & logs.
        let op_token = crate::auth::create_token(
            "operator@example.org",
            "test-jwt-secret-redact",
            Some("session".to_string()),
            3600,
        )
        .unwrap();
        let op_text = client
            .get(format!("http://{addr}/api/review?id=1"))
            .bearer_auth(&op_token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(op_text.contains("related_preexisting_dismissed"));
        assert!(op_text.contains(secret_bugid));
        assert!(op_text.contains(secret_premise));

        // Ordinary public reviews with no private pre-existing bug data keep
        // their public logs readable.
        let clean_body: serde_json::Value = client
            .get(format!("http://{addr}/api/review?id=2"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            clean_body["logs"]
                .as_str()
                .is_some_and(|s| s.contains("clean"))
        );
        assert_eq!(clean_body["inline_review"], "Clean inline report");

        for path in [
            "/api/review?id=4",
            "/api/review_log?id=4",
            "/api/patchset?id=qa-patch-1",
        ] {
            let text = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(
                text.contains("Public sibling inline report"),
                "{path} must preserve a public sibling report despite a tracked bug elsewhere in the series"
            );
            assert!(!text.contains(secret_bugid));
        }

        server_handle.abort();
    }

    #[test]
    fn test_redact_outer_reports_without_inner_duplicates() {
        for reports in [
            serde_json::json!({}),
            serde_json::json!({"summary": null, "review_inline": null, "inline_review": null}),
            serde_json::json!({"summary": "", "review_inline": "", "inline_review": ""}),
        ] {
            let mut output = serde_json::json!({
                "findings": [{"id": "PVF1", "preexisting": false, "premise_source_ids": ["C1"]}],
                "review_map": {"raw_concerns": [{"id": "C1", "preexisting": true}]}
            });
            output
                .as_object_mut()
                .unwrap()
                .extend(reports.as_object().unwrap().clone());
            let mut review = serde_json::json!({
                "output": output.to_string(),
                "summary": "Private premise summary",
                "inline_review": "Private premise inline report"
            });
            redact_review_private_preexisting(&mut review, false);
            let redacted: serde_json::Value =
                serde_json::from_str(review["output"].as_str().unwrap()).unwrap();
            assert_eq!(redacted["findings"], serde_json::json!([]));
            assert!(review["summary"].is_null());
            assert!(review["inline_review"].is_null());
        }
        let mut sibling = serde_json::json!({
            "output": "{\"findings\":[]}",
            "summary": "Public summary", "inline_review": "Public inline report"
        });
        redact_review_private_preexisting(&mut sibling, true);
        assert_eq!(sibling["summary"], "Public summary");
        assert_eq!(sibling["inline_review"], "Public inline report");
    }

    fn permitted_premise_review_for_redaction() -> serde_json::Value {
        let finding = serde_json::json!({
            "id":"PVF1", "preexisting":false, "finding_kind":"bug",
            "source_ids":["I1"], "raw_source_ids":["C1"], "premise_source_ids":["C1"],
            "problem":"Public regression",
            "premise_context":{"claim":"Private claim", "scope":"Private scope"}
        });
        serde_json::json!({
            "findings":[finding],
            "review_map":{
                "raw_concerns":[{"id":"C1", "preexisting":true, "description":"Private raw record"}],
                "verification":{"inconclusive_concerns":[
                    {"id":"I1", "preexisting":true, "source_ids":["C1"]}
                ]},
                "post_verification":{"findings":[finding]},
                "threads":[{"post_verification_id":"PVF1", "title":"Public regression",
                    "premise_context":{"claim":"Private claim", "scope":"Private scope"}}]
            }
        })
    }

    #[test]
    fn test_redact_permitted_premise_text_clears_rendered_reports() {
        for reports in [
            serde_json::json!({}),
            serde_json::json!({"summary":null, "review_inline":null, "inline_review":null}),
            serde_json::json!({"summary":"", "review_inline":"", "inline_review":""}),
            serde_json::json!({"summary":"Private claim", "review_inline":"Private scope",
                "inline_review":"Private scope"}),
        ] {
            let mut output = permitted_premise_review_for_redaction();
            output
                .as_object_mut()
                .unwrap()
                .extend(reports.as_object().unwrap().clone());
            let mut review = serde_json::json!({
                "output":output.to_string(), "summary":"Private claim", "inline_review":"Private scope"
            });
            redact_review_private_preexisting(&mut review, false);
            let output: serde_json::Value =
                serde_json::from_str(review["output"].as_str().unwrap()).unwrap();
            assert_eq!(output["findings"].as_array().unwrap().len(), 1);
            assert_eq!(output["findings"][0]["id"], "PVF1");
            assert_eq!(
                output["findings"][0]["premise_source_ids"],
                serde_json::json!(["C1"])
            );
            assert!(output["findings"][0].get("premise_context").is_none());
            assert!(review["summary"].is_null());
            assert!(review["inline_review"].is_null());
            assert!(!review.to_string().contains("Private"));
        }
    }

    #[test]
    fn test_redact_permitted_premise_text_without_top_findings_clears_reports() {
        let mut output = permitted_premise_review_for_redaction();
        output.as_object_mut().unwrap().remove("findings");
        output["summary"] = serde_json::json!("Private claim");
        output["inline_review"] = serde_json::json!("Private scope");
        let mut review = serde_json::json!({
            "output":output.to_string(), "summary":"Private claim", "inline_review":"Private scope"
        });
        redact_review_private_preexisting(&mut review, false);
        let output: serde_json::Value =
            serde_json::from_str(review["output"].as_str().unwrap()).unwrap();
        let findings = output["review_map"]["post_verification"]["findings"]
            .as_array()
            .unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["id"], "PVF1");
        assert!(findings[0].get("premise_context").is_none());
        assert_eq!(output["summary"], "");
        assert_eq!(output["inline_review"], "");
        assert!(review["summary"].is_null());
        assert!(review["inline_review"].is_null());
        assert!(!review.to_string().contains("Private"));
    }

    #[test]
    fn test_redact_permitted_premise_text_preserves_unrelated_reports() {
        let mut output = permitted_premise_review_for_redaction();
        output["findings"][0]
            .as_object_mut()
            .unwrap()
            .remove("premise_context");
        output["summary"] = serde_json::json!("Public summary");
        output["review_inline"] = serde_json::json!("Public inline report");
        output["inline_review"] = serde_json::json!("Public legacy report");
        let mut review = serde_json::json!({
            "output":output.to_string(), "summary":"Public outer summary",
            "inline_review":"Public outer report"
        });
        redact_review_private_preexisting(&mut review, false);
        let output: serde_json::Value =
            serde_json::from_str(review["output"].as_str().unwrap()).unwrap();
        assert_eq!(output["findings"].as_array().unwrap().len(), 1);
        assert_eq!(output["summary"], "Public summary");
        assert_eq!(output["review_inline"], "Public inline report");
        assert_eq!(output["inline_review"], "Public legacy report");
        assert_eq!(review["summary"], "Public outer summary");
        assert_eq!(review["inline_review"], "Public outer report");
        assert!(!review.to_string().contains("Private"));
    }

    #[test]
    fn test_redact_preserves_reports_when_only_premise_metadata_removed() {
        // Private premise candidates that never became report findings must not
        // clear unrelated public reports.
        let mut output = serde_json::json!({
            "findings": [
                {"id": "VF1", "preexisting": false, "problem": "Public finding"}
            ],
            "summary": "Public summary",
            "review_inline": "Public inline report",
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "preexisting": true, "description": "Private premise candidate"}
                ],
                "inconclusive_concerns": [
                    {"id": "I1", "preexisting": false, "premise_source_ids": ["C1"]}
                ],
                "verification": {
                    "findings": [
                        {"id": "VF1", "preexisting": false, "problem": "Public finding"}
                    ]
                }
            }
        });
        let redaction = redact_review_output_json(&mut output);
        assert!(redaction.changed);
        assert!(!redaction.summary_removed);
        assert!(!redaction.inline_review_removed);
        assert_eq!(output["summary"], "Public summary");
        assert_eq!(output["review_inline"], "Public inline report");
        assert_eq!(output["findings"].as_array().unwrap().len(), 1);
        assert_eq!(
            output["review_map"]["verification"]["findings"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            output["review_map"]["raw_concerns"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            output["review_map"]["inconclusive_concerns"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // Without a findings array the report cannot be proven unrelated, so a
        // private premise removal still clears it.
        let mut no_findings = serde_json::json!({
            "summary": "Report text",
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "preexisting": true, "description": "Private premise candidate"}
                ],
                "inconclusive_concerns": [
                    {"id": "I1", "preexisting": false, "premise_source_ids": ["C1"]}
                ]
            }
        });
        let redaction = redact_review_output_json(&mut no_findings);
        assert!(redaction.summary_removed);
        assert!(redaction.inline_review_removed);
        assert_eq!(no_findings["summary"], "");

        // A finding removed only from review_map does not clear reports while
        // the top-level findings array proves the report content.
        let mut map_finding = serde_json::json!({
            "findings": [],
            "summary": "Report text",
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "preexisting": true, "description": "Private premise candidate"}
                ],
                "post_verification_findings": [
                    {"id": "PVF1", "preexisting": false, "premise_source_ids": ["C1"]}
                ]
            }
        });
        let redaction = redact_review_output_json(&mut map_finding);
        assert!(!redaction.summary_removed);
        assert!(!redaction.inline_review_removed);
        assert_eq!(map_finding["summary"], "Report text");
        assert!(
            map_finding["review_map"]["post_verification_findings"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // Without a findings array the same review_map removal clears reports.
        let mut map_finding_without_findings = serde_json::json!({
            "summary": "Report text",
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "preexisting": true, "description": "Private premise candidate"}
                ],
                "post_verification_findings": [
                    {"id": "PVF1", "preexisting": false, "premise_source_ids": ["C1"]}
                ]
            }
        });
        let redaction = redact_review_output_json(&mut map_finding_without_findings);
        assert!(redaction.summary_removed);
        assert_eq!(map_finding_without_findings["summary"], "");
    }

    #[test]
    fn test_redact_preserves_separate_sashiko_patch_summary() {
        let mut review = serde_json::json!({
            "output": serde_json::json!({
                "findings":[{"id":"VF1","preexisting":true,"problem":"Private finding"}],
                "summary":"Change summary","review_inline":"Private report",
                "review_map":{"project":"sashiko","stages":[
                    {"name":"summary","skipped":false,"error":null}
                ]}
            }).to_string(),
            "summary":"Change summary","inline_review":"Private report"
        });
        redact_review_private_preexisting(&mut review, false);
        let output: serde_json::Value =
            serde_json::from_str(review["output"].as_str().unwrap()).unwrap();
        assert_eq!(output["summary"], "Change summary");
        assert_eq!(review["summary"], "Change summary");
        assert!(!review.to_string().contains("Private"));
    }

    #[test]
    fn test_redact_reports_containing_ordinary_private_findings() {
        let mut review = serde_json::json!({
            "output": serde_json::json!({
                "findings":[{"id":"VF1", "preexisting":true, "problem":"Private ordinary finding"}],
                "dismissed_concerns":[{"id":"PVD1", "source_ids":["I1"], "description":"Private dismissal"}],
                "review_map":{"verification":{"inconclusive_concerns":[{"id":"I1","preexisting":true}]}},
                "summary":"Private ordinary summary", "review_inline":"Private ordinary report"
            }).to_string(),
            "summary":"Private outer summary", "inline_review":"Private outer report"
        });
        redact_review_private_preexisting(&mut review, false);
        let output: serde_json::Value =
            serde_json::from_str(review["output"].as_str().unwrap()).unwrap();
        assert_eq!(output["findings"], serde_json::json!([]));
        assert!(!review.to_string().contains("Private"));
    }

    #[test]
    fn test_redact_preserves_public_findings_in_mixed_clusters_and_shared_concerns() {
        // Case 1: Mixed deduplication cluster G1 split into VF1 (preexisting: false, Medium)
        // and VF2 (preexisting: true), plus separate private cluster G2 (VF3) and public
        // dismissal cluster G3 (VD1 / D1).
        let mut mixed_cluster = serde_json::json!({
            "concerns_count": 3,
            "dismissed_concerns_count": 1,
            "findings": [
                {
                    "id": "VF1",
                    "stage_item_id": "VF1",
                    "problem": "perf: dtype_cache poisons entries when he->ms differs from dl",
                    "severity": "Medium",
                    "preexisting": false,
                    "source_ids": ["C1"],
                    "cluster_ids": ["G1"]
                }
            ],
            "concerns": [
                {
                    "id": "VF2",
                    "stage_item_id": "VF2",
                    "description": "Private preexisting null deref in __hist_entry__get_data_type",
                    "severity": "Medium",
                    "preexisting": true,
                    "source_ids": ["C2"],
                    "cluster_ids": ["G1"]
                },
                {
                    "id": "VF3",
                    "stage_item_id": "VF3",
                    "description": "Private preexisting leak in unrelated caller",
                    "severity": "Low",
                    "preexisting": true,
                    "source_ids": ["C3"],
                    "cluster_ids": ["G2"]
                }
            ],
            "dismissed_concerns": [
                {"id": "D1", "description": "Public dismissed concern", "preexisting": false}
            ],
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "description": "Public cache poisoning concern"},
                    {"id": "C2", "description": "Private preexisting NULL sym concern"},
                    {"id": "C3", "description": "Private preexisting caller leak concern"}
                ],
                "raw_dismissed_concerns": [
                    {"id": "D1", "description": "Public dismissed concern"}
                ],
                "deduplicated_clusters": [
                    {
                        "id": "G1",
                        "title": "Mixed cluster mentioning secret preexisting NULL sym bug",
                        "source_ids": ["C1", "C2"],
                        "concerns": [
                            {"id": "C1", "description": "Public cache poisoning concern"},
                            {"id": "C2", "description": "Private preexisting NULL sym concern"}
                        ]
                    },
                    {
                        "id": "G2",
                        "title": "Private cluster G2 title",
                        "source_ids": ["C3"],
                        "concerns": [
                            {"id": "C3", "description": "Private preexisting caller leak concern"}
                        ]
                    },
                    {
                        "id": "G3",
                        "title": "Public dismissed cluster G3",
                        "source_ids": ["D1"],
                        "dismissed_concerns": [
                            {"id": "D1", "description": "Public dismissed concern"}
                        ]
                    }
                ],
                "verification": {
                    "findings": [
                        {
                            "id": "VF1",
                            "stage_item_id": "VF1",
                            "problem": "perf: dtype_cache poisons entries when he->ms differs from dl",
                            "severity": "Medium",
                            "preexisting": false,
                            "source_ids": ["C1"],
                            "cluster_ids": ["G1"]
                        },
                        {
                            "id": "VF2",
                            "stage_item_id": "VF2",
                            "problem": "Private preexisting null deref in __hist_entry__get_data_type",
                            "severity": "Medium",
                            "preexisting": true,
                            "source_ids": ["C2"],
                            "cluster_ids": ["G1"]
                        },
                        {
                            "id": "VF3",
                            "stage_item_id": "VF3",
                            "problem": "Private preexisting leak in unrelated caller",
                            "severity": "Low",
                            "preexisting": true,
                            "source_ids": ["C3"],
                            "cluster_ids": ["G2"]
                        }
                    ],
                    "inconclusive_concerns": [],
                    "dismissed_concerns": [
                        {"id": "VD1", "source_ids": ["D1"], "cluster_ids": ["G3"], "description": "Public dismissal"}
                    ]
                },
                "post_verification": {"findings": [], "dismissed_concerns": []},
                "threads": [
                    {
                        "thread_id": "T1",
                        "outcome": "finding",
                        "title": "perf: dtype_cache poisons entries when he->ms differs from dl",
                        "severity": "Medium",
                        "preexisting": false,
                        "verification_id": "VF1",
                        "verification_ids": ["VF1"],
                        "raw_concern_ids": ["C1"]
                    },
                    {
                        "thread_id": "T2",
                        "outcome": "preexisting_concern",
                        "title": "Private preexisting null deref in __hist_entry__get_data_type",
                        "severity": "Medium",
                        "preexisting": true,
                        "verification_id": "VF2",
                        "verification_ids": ["VF2"],
                        "raw_concern_ids": ["C2"]
                    },
                    {
                        "thread_id": "T3",
                        "outcome": "preexisting_concern",
                        "title": "Private preexisting leak in unrelated caller",
                        "severity": "Low",
                        "preexisting": true,
                        "verification_id": "VF3",
                        "verification_ids": ["VF3"],
                        "raw_concern_ids": ["C3"]
                    },
                    {
                        "thread_id": "T4",
                        "outcome": "dismissed_1b",
                        "title": "Public dismissal",
                        "preexisting": false,
                        "verification_id": "VD1",
                        "verification_ids": ["VD1"],
                        "raw_dismissed_ids": ["D1"]
                    }
                ]
            }
        });

        assert!(redact_review_output_json(&mut mixed_cluster).changed);
        let serialized = mixed_cluster.to_string();

        // Public finding, its public raw concern C1, its thread, and public dismissal survive.
        assert_eq!(mixed_cluster["findings"].as_array().unwrap().len(), 1);
        assert_eq!(mixed_cluster["findings"][0]["id"], "VF1");
        assert_eq!(mixed_cluster["findings"][0]["severity"], "Medium");
        assert_eq!(
            mixed_cluster["review_map"]["verification"]["findings"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            mixed_cluster["review_map"]["verification"]["findings"][0]["id"],
            "VF1"
        );
        assert_eq!(
            mixed_cluster["review_map"]["raw_concerns"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(mixed_cluster["review_map"]["raw_concerns"][0]["id"], "C1");
        assert_eq!(mixed_cluster["concerns_count"], 1);
        assert_eq!(mixed_cluster["dismissed_concerns_count"], 1);
        assert_eq!(
            mixed_cluster["review_map"]["deduplicated_clusters"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            mixed_cluster["review_map"]["deduplicated_clusters"][0]["id"],
            "G3"
        );
        let thread_ids: Vec<&str> = mixed_cluster["review_map"]["threads"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["thread_id"].as_str())
            .collect();
        assert_eq!(thread_ids, vec!["T1", "T4"]);

        // Private findings, private concerns, and mixed/private cluster titles are gone.
        assert!(!serialized.contains("Private preexisting null deref"));
        assert!(!serialized.contains("Private preexisting leak"));
        assert!(!serialized.contains("Private preexisting NULL sym concern"));
        assert!(!serialized.contains("Private preexisting caller leak concern"));
        assert!(!serialized.contains("secret preexisting NULL sym bug"));
        assert!(!serialized.contains("Private cluster G2 title"));

        // Case 2: Single raw concern C1 spawning BOTH VF1 (preexisting: false) and VF2
        // (preexisting: true). C1 and G1 must be redacted (C1 may discuss the private bug),
        // while VF1 and its public thread must survive.
        let mut shared_concern = serde_json::json!({
            "concerns_count": 1,
            "findings": [
                {
                    "id": "VF1",
                    "stage_item_id": "VF1",
                    "problem": "perf: new regression from shared concern",
                    "severity": "Medium",
                    "preexisting": false,
                    "source_ids": ["C1"],
                    "cluster_ids": ["G1"]
                }
            ],
            "concerns": [
                {
                    "id": "VF2",
                    "stage_item_id": "VF2",
                    "description": "Private bug from shared concern",
                    "severity": "High",
                    "preexisting": true,
                    "source_ids": ["C1"],
                    "cluster_ids": ["G1"]
                }
            ],
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "description": "Raw concern discussing both new and secret preexisting bug"}
                ],
                "deduplicated_clusters": [
                    {
                        "id": "G1",
                        "title": "Cluster G1 secret title",
                        "source_ids": ["C1"],
                        "concerns": [
                            {"id": "C1", "description": "Raw concern discussing both new and secret preexisting bug"}
                        ]
                    }
                ],
                "verification": {
                    "findings": [
                        {
                            "id": "VF1",
                            "problem": "perf: new regression from shared concern",
                            "severity": "Medium",
                            "preexisting": false,
                            "source_ids": ["C1"],
                            "cluster_ids": ["G1"]
                        },
                        {
                            "id": "VF2",
                            "problem": "Private bug from shared concern",
                            "severity": "High",
                            "preexisting": true,
                            "source_ids": ["C1"],
                            "cluster_ids": ["G1"]
                        }
                    ],
                    "inconclusive_concerns": [],
                    "dismissed_concerns": []
                },
                "post_verification": {"findings": [], "dismissed_concerns": []},
                "threads": [
                    {
                        "thread_id": "T1",
                        "outcome": "finding",
                        "title": "perf: new regression from shared concern",
                        "severity": "Medium",
                        "preexisting": false,
                        "verification_id": "VF1",
                        "verification_ids": ["VF1"],
                        "raw_concern_ids": ["C1"]
                    },
                    {
                        "thread_id": "T2",
                        "outcome": "preexisting_concern",
                        "title": "Private bug from shared concern",
                        "severity": "High",
                        "preexisting": true,
                        "verification_id": "VF2",
                        "verification_ids": ["VF2"],
                        "raw_concern_ids": ["C1"]
                    }
                ]
            }
        });

        assert!(redact_review_output_json(&mut shared_concern).changed);
        let shared_str = shared_concern.to_string();
        assert_eq!(shared_concern["findings"].as_array().unwrap().len(), 1);
        assert_eq!(shared_concern["findings"][0]["id"], "VF1");
        assert_eq!(
            shared_concern["review_map"]["verification"]["findings"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            shared_concern["review_map"]["threads"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            shared_concern["review_map"]["threads"][0]["thread_id"],
            "T1"
        );
        assert!(
            shared_concern["review_map"]["raw_concerns"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            shared_concern["review_map"]["deduplicated_clusters"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(shared_concern["concerns_count"], 0);
        assert!(!shared_str.contains("Private bug from shared concern"));
        assert!(!shared_str.contains("secret preexisting bug"));
        assert!(!shared_str.contains("Cluster G1 secret title"));

        // Case 3: Historical pre-review_map row (no review_map) where concerns_count holds
        // total raw concerns (3) while top-level concerns only holds preexisting: true items (1).
        // Redacting the preexisting item must decrement concerns_count to 2, not zero it.
        let mut legacy_no_map = serde_json::json!({
            "concerns_count": 3,
            "findings": [
                {"problem": "mm: public regression", "severity": "Medium", "preexisting": false}
            ],
            "concerns": [
                {"description": "Private preexisting bug", "severity": "High", "preexisting": true}
            ]
        });
        assert!(redact_review_output_json(&mut legacy_no_map).changed);
        assert_eq!(legacy_no_map["findings"].as_array().unwrap().len(), 1);
        assert!(legacy_no_map["concerns"].as_array().unwrap().is_empty());
        assert_eq!(legacy_no_map["concerns_count"], 2);

        // Case 4: review_map.stages per-stage counts are recomputed after redaction so
        // hidden pre-existing items do not leak via stage counts.
        let mut with_stages = serde_json::json!({
            "concerns_count": 2,
            "findings": [
                {"id": "VF1", "problem": "Public bug", "severity": "Medium", "preexisting": false, "source_ids": ["C1"], "cluster_ids": ["G1"]}
            ],
            "review_map": {
                "stages": [
                    {"name": "goal", "concerns_count": 1, "dismissed_count": 0},
                    {"name": "security", "concerns_count": 1, "dismissed_count": 1},
                    {"name": "deduplication", "concerns_count": 2, "dismissed_count": 0},
                    {"name": "verification-1", "concerns_count": 2, "dismissed_count": 1},
                    {"name": "post-verification-1", "concerns_count": 1, "dismissed_count": 0}
                ],
                "raw_concerns": [
                    {"id": "C1", "stage": "goal", "description": "Public concern"},
                    {"id": "C2", "stage": "security", "description": "Private preexisting concern"}
                ],
                "raw_dismissed_concerns": [
                    {"id": "D1", "stage": "security", "description": "Public dismissal"}
                ],
                "deduplicated_clusters": [
                    {"id": "G1", "source_ids": ["C1", "C2"], "concerns": [{"id": "C1"}, {"id": "C2"}]},
                    {"id": "G2", "source_ids": ["D1"], "dismissed_concerns": [{"id": "D1"}]}
                ],
                "verification": {
                    "findings": [
                        {"id": "VF1", "verification_stage": "verification-1", "preexisting": false, "source_ids": ["C1"], "cluster_ids": ["G1"]},
                        {"id": "VF2", "verification_stage": "verification-1", "preexisting": true, "source_ids": ["C2"], "cluster_ids": ["G1"]}
                    ],
                    "inconclusive_concerns": [],
                    "dismissed_concerns": [
                        {"id": "VD1", "verification_stage": "verification-1", "source_ids": ["D1"], "cluster_ids": ["G2"]}
                    ]
                },
                "post_verification": {
                    "findings": [
                        {"id": "PVF1", "post_verification_stage": "post-verification-1", "preexisting": true, "source_ids": ["C2"]}
                    ],
                    "dismissed_concerns": []
                },
                "threads": []
            }
        });
        assert!(redact_review_output_json(&mut with_stages).changed);
        let stages = with_stages["review_map"]["stages"].as_array().unwrap();
        assert_eq!(stages[0]["concerns_count"], 1);
        assert_eq!(stages[1]["concerns_count"], 0);
        assert_eq!(stages[1]["dismissed_count"], 1);
        assert_eq!(stages[2]["concerns_count"], 1);
        assert_eq!(stages[3]["concerns_count"], 1);
        assert_eq!(stages[3]["dismissed_count"], 1);
        assert_eq!(stages[4]["concerns_count"], 0);
    }

    #[test]
    fn test_redact_post_verification_permits_resolved_evidence_references() {
        let mut payload = serde_json::json!({
            "findings": [
                {
                    "id": "PVF1",
                    "problem": "mm: public regression split from I1",
                    "severity": "High",
                    "preexisting": false,
                    "source_ids": ["I1"],
                    "raw_source_ids": ["C1"]
                },
                {
                    "id": "PVF3",
                    "problem": "mm: public regression resolved from preexisting I2",
                    "severity": "Medium",
                    "preexisting": false,
                    "source_ids": ["I2"],
                    "raw_source_ids": ["C2"],
                    "premise_source_ids": ["C2"]
                },
                {
                    "id": "PVF4",
                    "problem": "Sibling citing C2 without resolving I2",
                    "severity": "Medium",
                    "preexisting": false,
                    "source_ids": ["I3"],
                    "raw_source_ids": ["C3"],
                    "premise_source_ids": ["C2"]
                }
            ],
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "description": "Raw C1 feeding split I1"},
                    {"id": "C2", "preexisting": true, "description": "Raw C2 feeding preexisting I2"},
                    {"id": "C3", "description": "Raw C3 feeding dismissed preexisting I3"}
                ],
                "verification": {
                    "findings": [],
                    "inconclusive_concerns": [
                        {"id": "I1", "description": "Inconclusive I1 split into pub+priv", "preexisting": false, "source_ids": ["C1"]},
                        {"id": "I2", "description": "Inconclusive I2 thought preexisting", "preexisting": true, "source_ids": ["C2"]},
                        {"id": "I3", "description": "Inconclusive I3 preexisting later dismissed", "preexisting": true, "source_ids": ["C3"]}
                    ],
                    "dismissed_concerns": []
                },
                "post_verification": {
                    "findings": [
                        {
                            "id": "PVF1",
                            "problem": "mm: public regression split from I1",
                            "severity": "High",
                            "preexisting": false,
                            "source_ids": ["I1"],
                            "raw_source_ids": ["C1"]
                        },
                        {
                            "id": "PVF2",
                            "problem": "Private preexisting bug split from I1",
                            "severity": "High",
                            "preexisting": true,
                            "source_ids": ["I1"],
                            "raw_source_ids": ["C1"]
                        },
                        {
                            "id": "PVF3",
                            "problem": "mm: public regression resolved from preexisting I2",
                            "severity": "Medium",
                            "preexisting": false,
                            "source_ids": ["I2"],
                            "raw_source_ids": ["C2"],
                            "premise_source_ids": ["C2"]
                        },
                        {
                            "id": "PVF4",
                            "problem": "Sibling citing C2 without resolving I2",
                            "severity": "Medium",
                            "preexisting": false,
                            "source_ids": ["I3"],
                            "raw_source_ids": ["C3"],
                            "premise_source_ids": ["C2"]
                        }
                    ],
                    "dismissed_concerns": [
                        {
                            "id": "PVD1",
                            "description": "Dismissal discussing preexisting I3",
                            "source_ids": ["I3"],
                            "raw_source_ids": ["C3"]
                        }
                    ]
                },
                "verification_findings": [
                    {"id": "VF_PUB", "problem": "Legacy public finding", "preexisting": false, "source_ids": ["C1"]},
                    {"id": "VF_PRIV", "problem": "Legacy private finding", "preexisting": true, "source_ids": ["C1"]}
                ],
                "hard_cases": [
                    {"id": "H_PRIV", "description": "Legacy private hard case", "preexisting": true}
                ],
                "threads": [
                    {
                        "thread_id": "T1",
                        "outcome": "finding",
                        "title": "mm: public regression split from I1",
                        "preexisting": false,
                        "verification_kind": "inconclusive",
                        "verification_id": "I1",
                        "post_verification_id": "PVF1",
                        "raw_concern_ids": ["C1"]
                    },
                    {
                        "thread_id": "T2",
                        "outcome": "preexisting_concern",
                        "title": "Private preexisting bug split from I1",
                        "preexisting": true,
                        "verification_kind": "inconclusive",
                        "verification_id": "I1",
                        "post_verification_id": "PVF2",
                        "raw_concern_ids": ["C1"]
                    },
                    {
                        "thread_id": "T3",
                        "outcome": "finding",
                        "title": "mm: public regression resolved from preexisting I2",
                        "preexisting": false,
                        "verification_kind": "inconclusive",
                        "verification_id": "I2",
                        "post_verification_id": "PVF3",
                        "raw_concern_ids": ["C2"]
                    },
                    {
                        "thread_id": "T4",
                        "outcome": "dismissed_post_verification",
                        "title": "Dismissal discussing preexisting I3",
                        "preexisting": false,
                        "verification_kind": "inconclusive",
                        "verification_id": "I3",
                        "post_verification_id": "PVD1",
                        "raw_concern_ids": ["C3"]
                    }
                ]
            }
        });

        let secret = serde_json::json!({"claim":"Secret premise","scope":"Secret scope"});
        payload["findings"][1]["premise_context"] = secret.clone();
        payload["review_map"]["post_verification"]["findings"][2]["premise_context"] =
            secret.clone();
        payload["review_map"]["threads"][2]["premise_context"] = secret;
        assert!(redact_review_output_json(&mut payload).changed);
        let text = payload.to_string();

        assert!(!text.contains("Secret"));
        // Public post-verification findings PVF1 and PVF3 + legacy VF_PUB survive.
        let top_ids: Vec<&str> = payload["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["id"].as_str())
            .collect();
        assert_eq!(top_ids, vec!["PVF1", "PVF3"]);
        let pv_ids: Vec<&str> = payload["review_map"]["post_verification"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["id"].as_str())
            .collect();
        assert_eq!(pv_ids, vec!["PVF1", "PVF3"]);
        let thread_ids: Vec<&str> = payload["review_map"]["threads"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["thread_id"].as_str())
            .collect();
        assert_eq!(thread_ids, vec!["T1", "T3"]);
        assert_eq!(
            payload["review_map"]["verification_findings"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            payload["review_map"]["verification_findings"][0]["id"],
            "VF_PUB"
        );

        // Private PVF2/PVF4, I1/I2/I3, PVD1, raw concerns C1/C2/C3, and
        // legacy private items are redacted.
        assert!(!text.contains("Private preexisting bug split from I1"));
        assert!(!text.contains("Sibling citing C2 without resolving I2"));
        assert!(!text.contains("Inconclusive I1 split into pub+priv"));
        assert!(!text.contains("Inconclusive I2 thought preexisting"));
        assert!(!text.contains("Inconclusive I3 preexisting later dismissed"));
        assert!(!text.contains("Dismissal discussing preexisting I3"));
        assert!(!text.contains("Raw C1 feeding split I1"));
        assert!(!text.contains("Raw C2 feeding preexisting I2"));
        assert!(!text.contains("Raw C3 feeding dismissed preexisting I3"));
        assert!(!text.contains("Legacy private finding"));
        assert!(!text.contains("Legacy private hard case"));

        // PVF3 resolved I2, so it may cite I2's evidence ID. The evidence
        // record stays private and a sibling citing it without resolving the
        // verdict stays withheld.
        assert!(text.contains("mm: public regression resolved from preexisting I2"));
        assert_eq!(
            payload["findings"][1]["premise_source_ids"],
            serde_json::json!(["C2"])
        );
    }

    #[test]
    fn test_redact_withheld_resolution_never_grants_sibling_access() {
        let resolving = serde_json::json!({
            "id":"PVF1", "preexisting":false, "finding_kind":"bug",
            "source_ids":["I1"], "raw_source_ids":["C1","C2"],
            "premise_source_ids":["C1","C4"], "problem":"Private resolution"
        });
        let sibling = serde_json::json!({
            "id":"PVF2", "preexisting":false, "source_ids":["I2"],
            "stage_item_id":"PVF3", "post_verification_id":"PVF3",
            "premise_source_ids":["C1"], "problem":"Private sibling"
        });
        let public = serde_json::json!({
            "id":"PVF3", "preexisting":false, "finding_kind":"bug",
            "source_ids":["I1"], "raw_source_ids":["C1","C2"],
            "premise_source_ids":["C1"], "problem":"Public regression"
        });
        let mut output = serde_json::json!({
            "summary":"Private resolution", "review_inline":"Private sibling",
            "findings":[resolving, sibling, public],
            "review_map":{
                "raw_concerns":[
                    {"id":"C1","description":"Private raw concern","preexisting":true},
                    {"id":"C2","description":"Private merged evidence"},
                    {"id":"C5","description":"Unrelated public evidence"},
                    {"id":"C4","description":"Private last hop","premise_source_ids":["C3"]},
                    {"id":"C3","description":"Private first hop","premise_source_ids":["C1"]}
                ],
                "deduplicated_clusters":[
                    {"id":"G1","title":"Private cluster","source_ids":["C1","C2"]}
                ],
                "verification":{"inconclusive_concerns":[
                    {"id":"I1","stage_item_id":"I2","description":"Private verdict","preexisting":true,
                     "source_ids":["C1","C2"],"cluster_ids":["G1"]},
                    {"id":"I2","preexisting":false,"source_ids":["C5"]}
                ]},
                "post_verification":{"findings":[public,resolving,sibling]},
                "threads":[{"post_verification_id":"PVF1","outcome":"finding","title":"Private copy"}]
            }
        });
        assert!(redact_review_output_json(&mut output).changed);
        assert_eq!(output["findings"], serde_json::json!([public]));
        assert_eq!(
            output["review_map"]["post_verification"]["findings"],
            output["findings"]
        );
        assert_eq!(output["review_map"]["raw_concerns"][0]["id"], "C5");
        assert_eq!(
            output["review_map"]["verification"]["inconclusive_concerns"][0]["id"],
            "I2"
        );
        assert!(!output.to_string().contains("Private"));
    }

    #[test]
    fn test_redact_withheld_premise_finding_checks_private_raw_sources() {
        for resolved in [false, true] {
            let finding = serde_json::json!({
                "id":"PVF1","preexisting":false,"finding_kind":"bug",
                "source_ids":["I1","I2"],"raw_source_ids":["C1","C2"],
                "premise_source_ids":["C1"],"problem":"Premise derivative"
            });
            let public = serde_json::json!({
                "id":"PVF2","preexisting":false,"source_ids":["I1"],
                "raw_source_ids":["C1"],"problem":"Independent public finding"
            });
            let mut output = serde_json::json!({
                "findings":if resolved { vec![finding.clone(),public.clone()] } else { vec![public.clone()] },
                "summary":"Public summary","review_inline":"Public report",
                "review_map":{
                    "raw_concerns":[{"id":"C1","description":"Public raw candidate"},
                        {"id":"C2","description":"Private raw candidate"}],
                    "verification":{
                        "findings":[{"id":"VF1","preexisting":true,"raw_source_ids":["C2"]}],
                        "inconclusive_concerns":[
                            {"id":"I1","preexisting":false,"source_ids":["C1"],"premise_source_ids":["C1"]},
                            {"id":"I2","preexisting":resolved,"source_ids":["C2"],"premise_source_ids":["C1"]}
                        ]
                    },
                    "post_verification":{"findings":[finding,public]},
                    "threads":[{"outcome":"finding","post_verification_id":"PVF1","title":"Premise derivative"},
                        {"outcome":"finding","post_verification_id":"PVF2","title":"Independent public finding"}]
                }
            });
            redact_review_output_json(&mut output);
            let text = output.to_string();
            assert!(!text.contains("Private raw candidate"));
            assert!(text.contains("Independent public finding"));
            assert_eq!(text.contains("Premise derivative"), resolved);
            assert_eq!(output["summary"], "Public summary");
        }
    }

    #[test]
    fn test_redact_follows_premise_evidence_chain_to_fixed_point() {
        let mut output = serde_json::json!({
            "findings": [
                {
                    "id": "PVF_CHAIN", "problem": "Derived from the chain", "preexisting": false,
                    "premise_source_ids": ["C3"]
                }
            ],
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "description": "Private root evidence", "preexisting": true},
                    {"id": "C2", "description": "Second hop evidence", "premise_source_ids": ["C1"]},
                    {"id": "C3", "description": "Third hop evidence", "premise_source_ids": ["C2"]}
                ],
                "verification": {
                    "findings": [
                        {
                            "id": "VF_PRIVATE", "problem": "Private verdict", "preexisting": true,
                            "source_ids": ["C1"]
                        }
                    ],
                    "inconclusive_concerns": [],
                    "dismissed_concerns": []
                },
                "post_verification": {"findings": [], "dismissed_concerns": []},
                "threads": []
            }
        });
        assert!(redact_review_output_json(&mut output).changed);
        assert!(
            output["findings"].as_array().unwrap().is_empty(),
            "a finding citing the end of a private evidence chain must be withheld"
        );
        let text = output.to_string();
        assert!(!text.contains("Private root evidence"));
        assert!(!text.contains("Second hop evidence"));
        assert!(!text.contains("Third hop evidence"));
        assert!(!text.contains("Private verdict"));
    }

    #[tokio::test]
    async fn test_public_patchset_endpoints_keep_medium_finding_from_mixed_cluster() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.jwt_secret = Some("test-jwt-secret-mixed".to_string());
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        let settings = Arc::new(settings);
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();

        let output_raw = serde_json::json!({
            "concerns_count": 2,
            "findings": [
                {
                    "id": "VF1",
                    "stage_item_id": "VF1",
                    "problem": "perf: dtype_cache uses he->ms instead of annotated symbol",
                    "severity": "Medium",
                    "preexisting": false,
                    "source_ids": ["C1"],
                    "cluster_ids": ["G1"]
                }
            ],
            "concerns": [
                {
                    "id": "VF2",
                    "stage_item_id": "VF2",
                    "description": "Secret preexisting NULL deref",
                    "severity": "Medium",
                    "preexisting": true,
                    "source_ids": ["C2"],
                    "cluster_ids": ["G1"]
                }
            ],
            "review_map": {
                "raw_concerns": [
                    {"id": "C1", "description": "Public cache poisoning concern"},
                    {"id": "C2", "description": "Secret preexisting NULL deref concern"}
                ],
                "deduplicated_clusters": [
                    {
                        "id": "G1",
                        "title": "Secret mixed cluster title",
                        "source_ids": ["C1", "C2"],
                        "concerns": [
                            {"id": "C1", "description": "Public cache poisoning concern"},
                            {"id": "C2", "description": "Secret preexisting NULL deref concern"}
                        ]
                    }
                ],
                "verification": {
                    "findings": [
                        {
                            "id": "VF1",
                            "problem": "perf: dtype_cache uses he->ms instead of annotated symbol",
                            "severity": "Medium",
                            "preexisting": false,
                            "source_ids": ["C1"],
                            "cluster_ids": ["G1"]
                        },
                        {
                            "id": "VF2",
                            "problem": "Secret preexisting NULL deref",
                            "severity": "Medium",
                            "preexisting": true,
                            "source_ids": ["C2"],
                            "cluster_ids": ["G1"]
                        }
                    ],
                    "inconclusive_concerns": [],
                    "dismissed_concerns": []
                },
                "post_verification": {"findings": [], "dismissed_concerns": []},
                "threads": [
                    {
                        "thread_id": "T1",
                        "outcome": "finding",
                        "title": "perf: dtype_cache uses he->ms instead of annotated symbol",
                        "severity": "Medium",
                        "preexisting": false,
                        "verification_id": "VF1",
                        "raw_concern_ids": ["C1"]
                    },
                    {
                        "thread_id": "T2",
                        "outcome": "preexisting_concern",
                        "title": "Secret preexisting NULL deref",
                        "severity": "Medium",
                        "preexisting": true,
                        "verification_id": "VF2",
                        "raw_concern_ids": ["C2"]
                    }
                ]
            }
        })
        .to_string();

        let tx = db.begin_immediate_transaction().await.unwrap();
        tx.execute(
            "INSERT INTO patchsets (id, slug, status, subject, author, date, total_parts, received_parts)
             VALUES (1, 'mixed-cluster-1', 'Reviewed', '[PATCH] perf: cache dtype', 'Dev <dev@example.org>', 1000, 1, 1)",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO messages (message_id, subject, author, date, body)
             VALUES ('<mixed-1@example.org>', '[PATCH] perf: cache dtype', 'Dev <dev@example.org>', 1000, 'body')",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO patches (id, patchset_id, message_id, part_index)
             VALUES (1, 1, '<mixed-1@example.org>', 1)",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO ai_interactions (id, provider, model, input_context, output_raw, tokens_in, tokens_out, created_at)
             VALUES ('ai-mixed', 'test', 'm', 'secret prompt', ?1, 10, 5, 1000)",
            libsql::params![output_raw],
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO reviews (id, patchset_id, patch_id, status, interaction_id, inline_review, logs, created_at)
             VALUES (1, 1, 1, 'Reviewed', 'ai-mixed', '[Severity: Medium]\nCache poisoning', '[{\"role\":\"assistant\",\"content\":\"preexisting: true\"}]', 1000)",
            (),
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO findings (review_id, severity, problem, preexisting)
             VALUES (1, 2, 'perf: dtype_cache uses he->ms instead of annotated symbol', 0),
                    (1, 2, 'Secret preexisting NULL deref', 1)",
            (),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(settings, db, event_tx, fetch_tx, ServerOptions::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();

        // /api/patchsets reports findings_medium = 1 from SQL.
        let list_body: serde_json::Value = client
            .get(format!("http://{addr}/api/patchsets"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_body["items"][0]["findings_medium"], 1);

        // /api/patchset, /api/patch, and /api/review all preserve the 1 Medium public
        // finding while still redacting the private preexisting sibling and logs.
        for path in [
            "/api/patchset?id=mixed-cluster-1",
            "/api/patch?id=mixed-cluster-1",
            "/api/review?id=1",
        ] {
            let body: serde_json::Value = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let review = if body.get("reviews").is_some() {
                &body["reviews"][0]
            } else {
                &body
            };
            let output_str = review["output"].as_str().expect("redacted output JSON");
            let output: serde_json::Value = serde_json::from_str(output_str).unwrap();
            assert_eq!(
                output["findings"].as_array().unwrap().len(),
                1,
                "{path} must preserve the public Medium finding"
            );
            assert_eq!(output["findings"][0]["severity"], "Medium");
            assert_eq!(output["concerns_count"], 1);
            assert!(
                review.get("logs").is_none_or(|v| v.is_null()),
                "{path} must withhold logs when private preexisting items were redacted"
            );
            assert!(
                review.get("input").is_none_or(|v| v.is_null()),
                "{path} must withhold input when private preexisting items were redacted"
            );
            assert!(!output_str.contains("Secret preexisting NULL deref"));
            assert!(!output_str.contains("Secret mixed cluster title"));
        }

        // Operators with global bug visibility still receive full unredacted output and logs.
        let op_token = crate::auth::create_token(
            "operator@example.org",
            "test-jwt-secret-mixed",
            Some("session".to_string()),
            3600,
        )
        .unwrap();
        let op_body: serde_json::Value = client
            .get(format!("http://{addr}/api/review?id=1"))
            .bearer_auth(&op_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            op_body["output"]
                .as_str()
                .unwrap()
                .contains("Secret preexisting NULL deref")
        );
        assert!(op_body["logs"].as_str().is_some());

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_auth_verify_page_isolation_and_single_use_sign_in_token() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.jwt_secret = Some("test-jwt-secret-single-use".to_string());
        settings.server.acl.admins = vec!["admin@example.org".to_string()];
        let settings = Arc::new(settings);
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(settings, db, event_tx, fetch_tx, ServerOptions::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();

        // /auth/verify serves a minimal page with strict security headers and
        // no third-party scripts (no Google Analytics, no jsDelivr).
        let page = client
            .get(format!("http://{addr}/auth/verify?token=dummy-token"))
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), 200);
        assert_eq!(
            page.headers()
                .get("referrer-policy")
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert_eq!(
            page.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            page.headers()
                .get("x-frame-options")
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert!(page.headers().get("content-security-policy").is_some());
        let html = page.text().await.unwrap();
        assert!(!html.contains("googletagmanager"));
        assert!(!html.contains("G-MWD10CMTCP"));
        assert!(!html.contains("jsdelivr"));
        assert!(html.contains("sashiko_session_token"));
        assert!(html.contains("sashiko_session_email"));
        assert!(!html.contains("sashiko_api_token"));

        // Sign-in link JWT is strictly single-use across both POST and GET.
        let sign_in_jwt = crate::auth::create_token(
            "admin@example.org",
            "test-jwt-secret-single-use",
            Some("sign_in_link".to_string()),
            1800,
        )
        .unwrap();

        let first = client
            .post(format!("http://{addr}/api/auth/verify"))
            .json(&serde_json::json!({ "token": sign_in_jwt }))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(
            first
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let first_body: serde_json::Value = first.json().await.unwrap();
        assert!(first_body["token"].as_str().is_some());

        // Replaying the same sign-in JWT via POST or GET must be rejected.
        let replay_post = client
            .post(format!("http://{addr}/api/auth/verify"))
            .json(&serde_json::json!({ "token": sign_in_jwt }))
            .send()
            .await
            .unwrap();
        assert_eq!(replay_post.status(), 401);

        let replay_get = client
            .get(format!(
                "http://{addr}/api/auth/verify?token={}",
                sign_in_jwt
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(replay_get.status(), 401);

        // Even a token whose nominal `exp` is slightly in the past (still within
        // jsonwebtoken's 60-second validation leeway) must remain single-use.
        let now_secs = chrono::Utc::now().timestamp() as u64;
        let leeway_claims = crate::auth::Claims {
            sub: "admin@example.org".to_string(),
            exp: now_secs.saturating_sub(10),
            typ: Some("sign_in_link".to_string()),
            iat: Some(now_secs.saturating_sub(100)),
            sid: None,
            max_bug_access: None,
        };
        let leeway_jwt = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &leeway_claims,
            &jsonwebtoken::EncodingKey::from_secret(b"test-jwt-secret-single-use").unwrap(),
        )
        .unwrap();
        let leeway_first = client
            .post(format!("http://{addr}/api/auth/verify"))
            .json(&serde_json::json!({ "token": leeway_jwt }))
            .send()
            .await
            .unwrap();
        assert_eq!(leeway_first.status(), 200);
        let leeway_replay = client
            .post(format!("http://{addr}/api/auth/verify"))
            .json(&serde_json::json!({ "token": leeway_jwt }))
            .send()
            .await
            .unwrap();
        assert_eq!(leeway_replay.status(), 401);

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_bug_path_rejects_control_chars_and_sets_security_headers() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        let settings = Arc::new(settings);
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(settings, db, event_tx, fetch_tx, ServerOptions::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // Percent-encoded control chars must return 400 rather than panicking
        // inside Redirect::temporary.
        let bad = client
            .get(format!("http://{addr}/bug/linux-123%0d%0aSet-Cookie:a=b"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 400);

        // Valid slug redirects cleanly and includes baseline security headers.
        let ok = client
            .get(format!("http://{addr}/bug/linux-abc_123"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 307);
        assert_eq!(
            ok.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/#/bug/linux-abc_123")
        );
        assert_eq!(
            ok.headers()
                .get("x-frame-options")
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            ok.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            ok.headers()
                .get("referrer-policy")
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert!(ok.headers().get("content-security-policy").is_some());

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_health_check_email_worker_heartbeat() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let settings = Arc::new(settings);

        let now = chrono::Utc::now().timestamp();
        let hb = Arc::new(std::sync::atomic::AtomicI64::new(now));

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings,
            db,
            event_tx,
            fetch_tx,
            ServerOptions {
                smtp_enabled: true,
                email_worker_heartbeat: Some(hb.clone()),
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let health_url = format!("http://{}/health", addr);

        // Fresh heartbeat -> 200 OK
        let resp = client.get(&health_url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Stale heartbeat (> 300s old) -> 503 SERVICE_UNAVAILABLE
        hb.store(
            now - EMAIL_WORKER_STALE_SECONDS - 10,
            std::sync::atomic::Ordering::Relaxed,
        );
        let resp = client.get(&health_url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        let robots_resp = client
            .get(format!("http://{}/robots.txt", addr))
            .send()
            .await
            .unwrap();
        assert_eq!(robots_resp.status(), StatusCode::OK);
        assert_eq!(
            robots_resp
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        let robots_body = robots_resp.text().await.unwrap();
        assert!(robots_body.contains("Disallow: /api/"));
        assert!(robots_body.contains("Disallow: /bug/"));
    }

    #[tokio::test]
    async fn test_release_patchset_embargo_authorization_and_endpoint() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.testing_mode = false;
        settings.server.read_only = false;
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        settings.server.acl.review = vec!["reviewer@example.org".to_string()];
        settings.server.acl.blocklist = vec!["blocked@example.org".to_string()];
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let settings = Arc::new(settings);

        let now = chrono::Utc::now().timestamp();
        let thread_id = db
            .create_thread("<embargo-srv@example.com>", "[PATCH] btrfs: fix", now)
            .await
            .unwrap();
        let ps_id = db
            .create_patchset(
                thread_id,
                None,
                "<embargo-srv@example.com>",
                "[PATCH] btrfs: fix",
                "Author <author@example.com>",
                now,
                1,
                1,
                "",
                "",
                Some(1),
                1,
                None,
                false,
                None,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        db.create_message(
            "<embargo-srv@example.com>",
            thread_id,
            None,
            "Author <author@example.com>",
            "[PATCH] btrfs: fix",
            now,
            "",
            "",
            "",
            None,
            None,
        )
        .await
        .unwrap();
        let patch_id = db
            .create_patch(ps_id, "<embargo-srv@example.com>", 1, "diff")
            .await
            .unwrap();
        let review_id = db
            .create_review(ps_id, Some(patch_id), "gemini", "gemini-2.5", None, None)
            .await
            .unwrap();
        db.complete_review(
            review_id,
            "Reviewed",
            "Found high severity issue",
            Some("Use-after-free in btrfs"),
            None,
            Some("inline review text"),
            Some("{\"step\":\"done\"}"),
        )
        .await
        .unwrap();
        db.create_finding(crate::db::Finding {
            review_id,
            severity: crate::db::Severity::High,
            severity_explanation: Some("Exploitable UAF".to_string()),
            problem: "Use-after-free in btrfs".to_string(),
            preexisting: Some(false),
            locations: None,
        })
        .await
        .unwrap();
        db.update_patchset_status(ps_id, "Reviewed").await.unwrap();
        db.set_patchset_embargo_until(ps_id, now + 3600)
            .await
            .unwrap();
        db.add_patchset_maintainer_sections(
            ps_id,
            &[
                crate::db::AttributedSubsystem::from_maintainers("BTRFS FILE SYSTEM"),
                crate::db::AttributedSubsystem::from_path_prefix("fs/btrfs"),
            ],
        )
        .await
        .unwrap();

        let maintainers_text = r#"
Maintainers List
===================

BTRFS FILE SYSTEM
M:	Chris Mason <clm@fb.com>
R:	Josef Bacik <josef@toxicpanda.com>
M:	Blocked Maintainer <blocked@example.org>
S:	Maintained
F:	fs/btrfs/

NETWORKING [GENERAL]
M:	David S. Miller <davem@davemloft.net>
S:	Maintained
F:	net/

THE REST
M:	Linus Torvalds <torvalds@linux-foundation.org>
S:	Buried alive in reporters
F:	*
"#;
        let index =
            crate::maintainers::MaintainersIndex::from_reader(maintainers_text.as_bytes()).unwrap();
        let acl = &settings.server.acl;

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let state = Arc::new(AppState {
            db: db.clone(),
            sender: event_tx,
            fetch_sender: fetch_tx,
            settings: settings.clone(),
            read_only: false,
            allow_all_submit: false,
            smtp_enabled: false,
            dry_run: true,
            local_token: None,
            email_worker_heartbeat: None,
            forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
            patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(2)),
            messages_homepage_cache: AsyncCache::new(Duration::from_secs(2)),
            patchsets_count_cache: AsyncCache::new(Duration::from_secs(10)),
            messages_count_cache: AsyncCache::new(Duration::from_secs(10)),
            stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
            stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
            stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
            bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(60)),
            pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
            stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
            project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
            stats_api: StatsApiResources::new(),
            sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
        });

        let headers = axum::http::HeaderMap::new();
        let auth_for = |email: &str| {
            crate::auth::OptionalAuthUser(Some(crate::auth::AuthUser {
                email: email.to_string(),
                typ: Some("session".to_string()),
                iat: Some(now as u64),
                sid: None,
                max_bug_access: None,
            }))
        };
        let query = || PatchQuery {
            id: ps_id.to_string(),
            page: None,
            per_page: None,
            limit: None,
        };
        let msgid_query = || PatchQuery {
            id: "<embargo-srv@example.com>".to_string(),
            page: None,
            per_page: None,
            limit: None,
        };
        let list_pagination = || Pagination {
            page: Some(1),
            per_page: Some(50),
            q: None,
            mailing_list: None,
        };

        // Anonymous sequential numeric patchset lookup is forbidden.
        assert_eq!(
            get_patchset(
                crate::auth::OptionalAuthUser(None),
                OptionalPrincipal(Principal::anonymous()),
                headers.clone(),
                State(state.clone()),
                Query(query()),
            )
            .await
            .unwrap_err(),
            StatusCode::FORBIDDEN
        );

        // 1. Anonymous caller sees Embargoed with empty reviews, zeroed list counts,
        // 404 on /api/review, and 403 on release_patchset_embargo.
        let Json(anon_details) = get_patchset(
            crate::auth::OptionalAuthUser(None),
            OptionalPrincipal(Principal::anonymous()),
            headers.clone(),
            State(state.clone()),
            Query(msgid_query()),
        )
        .await
        .unwrap();
        assert_eq!(anon_details["status"], "Embargoed");
        assert_eq!(anon_details["can_view_embargoed"], false);
        assert_eq!(anon_details["can_release_embargo"], false);
        assert_eq!(anon_details["reviews"].as_array().unwrap().len(), 0);

        let Json(anon_list) = list_patchsets(
            crate::auth::OptionalAuthUser(None),
            OptionalPrincipal(Principal::anonymous()),
            headers.clone(),
            State(state.clone()),
            Query(list_pagination()),
        )
        .await
        .unwrap();
        assert_eq!(anon_list.items[0].status.as_deref(), Some("Embargoed"));
        assert_eq!(anon_list.items[0].findings_high, Some(0));

        let rev_err = get_review(
            crate::auth::OptionalAuthUser(None),
            OptionalPrincipal(Principal::anonymous()),
            headers.clone(),
            State(state.clone()),
            Query(ReviewQuery {
                id: Some(review_id),
                patchset_id: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(rev_err, StatusCode::NOT_FOUND);

        let err = release_patchset_embargo(
            crate::auth::OptionalAuthUser(None),
            OptionalPrincipal(Principal::anonymous()),
            headers.clone(),
            State(state.clone()),
            Query(query()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);

        // 2. Unrelated subsystem maintainer (davem) and blocklisted maintainer are denied
        // both viewing embargoed results and releasing the embargo.
        assert_eq!(
            get_patchset(
                auth_for("blocked@example.org"),
                OptionalPrincipal(Principal::resolve("blocked@example.org", acl, Some(&index))),
                headers.clone(),
                State(state.clone()),
                Query(query()),
            )
            .await
            .unwrap_err(),
            StatusCode::FORBIDDEN
        );
        for email in [
            "davem@davemloft.net",
            "stranger@example.org",
            "blocked@example.org",
        ] {
            let p = Principal::resolve(email, acl, Some(&index));
            let Json(d) = get_patchset(
                auth_for(email),
                OptionalPrincipal(p.clone()),
                headers.clone(),
                State(state.clone()),
                Query(msgid_query()),
            )
            .await
            .unwrap();
            assert_eq!(
                d["can_view_embargoed"], false,
                "{email} should not have can_view_embargoed"
            );
            assert_eq!(
                d["can_release_embargo"], false,
                "{email} should not have can_release_embargo"
            );
            assert_eq!(
                d["reviews"].as_array().unwrap().len(),
                0,
                "{email} should not see embargoed reviews"
            );
            let Json(list) = list_patchsets(
                auth_for(email),
                OptionalPrincipal(p.clone()),
                headers.clone(),
                State(state.clone()),
                Query(list_pagination()),
            )
            .await
            .unwrap();
            assert_eq!(
                list.items[0].findings_high,
                Some(0),
                "{email} should not see embargoed finding counts"
            );
            let err = release_patchset_embargo(
                auth_for(email),
                OptionalPrincipal(p),
                headers.clone(),
                State(state.clone()),
                Query(query()),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, StatusCode::FORBIDDEN);
        }

        // 3. Scoped API token with Read ceiling for the subsystem maintainer CAN view
        // embargoed results, but is denied releasing the embargo.
        let clm_read = Principal::resolve("clm@fb.com", acl, Some(&index))
            .with_max_access(Some(crate::access::BugAccess::Read));
        let clm_api_auth = || {
            crate::auth::OptionalAuthUser(Some(crate::auth::AuthUser {
                email: "clm@fb.com".to_string(),
                typ: Some("api_token".to_string()),
                iat: Some(now as u64),
                sid: None,
                max_bug_access: Some("read".to_string()),
            }))
        };
        let Json(clm_read_details) = get_patchset(
            clm_api_auth(),
            OptionalPrincipal(clm_read.clone()),
            headers.clone(),
            State(state.clone()),
            Query(query()),
        )
        .await
        .unwrap();
        assert_eq!(clm_read_details["status"], "Embargoed");
        assert_eq!(clm_read_details["can_view_embargoed"], true);
        assert_eq!(clm_read_details["can_release_embargo"], false);
        assert_eq!(clm_read_details["reviews"].as_array().unwrap().len(), 1);
        assert_eq!(
            clm_read_details["reviews"][0]["inline_review"],
            "inline review text"
        );
        assert_eq!(
            clm_read_details["reviews"][0]["logs"],
            "{\"step\":\"done\"}"
        );
        assert_eq!(clm_read_details["reviews"][0]["patch_id"], patch_id);

        let err = release_patchset_embargo(
            clm_api_auth(),
            OptionalPrincipal(clm_read),
            headers.clone(),
            State(state.clone()),
            Query(query()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);

        // 4. Corresponding maintainer (M:), reviewer (R:), global maintainer, operator,
        // and ACL Permission::Review holder all see embargoed results immediately AND
        // have can_release_embargo = true while status remains "Embargoed".
        for email in [
            "clm@fb.com",
            "josef@toxicpanda.com",
            "torvalds@linux-foundation.org",
            "operator@example.org",
            "reviewer@example.org",
        ] {
            let p = Principal::resolve(email, acl, Some(&index));
            let Json(d) = get_patchset_summary(
                auth_for(email),
                OptionalPrincipal(p.clone()),
                headers.clone(),
                State(state.clone()),
                Query(query()),
            )
            .await
            .unwrap();
            assert_eq!(d["status"], "Embargoed");
            assert_eq!(
                d["can_view_embargoed"], true,
                "{email} should have can_view_embargoed"
            );
            assert_eq!(
                d["can_release_embargo"], true,
                "{email} should have can_release_embargo"
            );
            assert_eq!(
                d["reviews"].as_array().unwrap().len(),
                1,
                "{email} should see embargoed reviews on summary"
            );
            assert!(
                d["reviews"][0].get("logs").is_none(),
                "summary endpoint must omit review logs"
            );

            let Json(list) = list_patchsets(
                auth_for(email),
                OptionalPrincipal(p.clone()),
                headers.clone(),
                State(state.clone()),
                Query(list_pagination()),
            )
            .await
            .unwrap();
            assert_eq!(list.items[0].status.as_deref(), Some("Embargoed"));
            assert_eq!(
                list.items[0].findings_high,
                Some(1),
                "{email} should see embargoed finding counts in list_patchsets"
            );

            let Json(rev) = get_review(
                auth_for(email),
                OptionalPrincipal(p),
                headers.clone(),
                State(state.clone()),
                Query(ReviewQuery {
                    id: Some(review_id),
                    patchset_id: None,
                }),
            )
            .await
            .unwrap();
            assert_eq!(rev["id"], review_id);
        }

        // Verify the shared homepage cache was not polluted by maintainer list_patchsets calls.
        let Json(anon_list_after) = list_patchsets(
            crate::auth::OptionalAuthUser(None),
            OptionalPrincipal(Principal::anonymous()),
            headers.clone(),
            State(state.clone()),
            Query(list_pagination()),
        )
        .await
        .unwrap();
        assert_eq!(anon_list_after.items[0].findings_high, Some(0));

        // 5. Corresponding maintainer releases the embargo; patchset immediately becomes Reviewed.
        let clm = Principal::resolve("clm@fb.com", acl, Some(&index));
        let Json(res) = release_patchset_embargo(
            auth_for("clm@fb.com"),
            OptionalPrincipal(clm.clone()),
            headers.clone(),
            State(state.clone()),
            Query(query()),
        )
        .await
        .unwrap();
        assert_eq!(res["status"], "released");
        assert_eq!(res["released"], true);

        // Re-releasing an already released patchset is idempotent.
        let Json(res_again) = release_patchset_embargo(
            auth_for("clm@fb.com"),
            OptionalPrincipal(clm.clone()),
            headers.clone(),
            State(state.clone()),
            Query(query()),
        )
        .await
        .unwrap();
        assert_eq!(res_again["status"], "released");
        assert_eq!(res_again["released"], false);

        let Json(after_details) = get_patchset(
            auth_for("clm@fb.com"),
            OptionalPrincipal(clm),
            headers,
            State(state),
            Query(query()),
        )
        .await
        .unwrap();
        assert_eq!(after_details["status"], "Reviewed");
        assert_eq!(after_details["can_release_embargo"], false);
        assert_eq!(after_details["reviews"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_forge_webhook_persists_fetch_queue_and_deduplicates_completed() {
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.forge.enabled = true;
        settings.forge.webhook_secret = None;

        let (event_tx, _event_rx) = mpsc::channel(10);
        // Drop the fetch receiver deliberately to prove durability in fetch_queue
        // does not depend on an in-memory channel send succeeding.
        let (fetch_tx, fetch_rx) = mpsc::channel(1);
        drop(fetch_rx);

        let state = Arc::new(AppState {
            settings: Arc::new(settings),
            db: db.clone(),
            sender: event_tx,
            fetch_sender: fetch_tx,
            read_only: false,
            forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
            allow_all_submit: true,
            smtp_enabled: false,
            dry_run: true,
            local_token: None,
            email_worker_heartbeat: None,
            sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
            stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
            stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
            stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
            messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
            pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
            stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
            project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
            stats_api: StatsApiResources::new(),
        });

        let payload = serde_json::json!({
            "action": "opened",
            "number": 42,
            "pull_request": {
                "number": 42,
                "title": "Persist fetch_queue requests",
                "html_url": "https://github.com/sashiko-dev/sashiko/pull/42",
                "draft": false,
                "user": { "login": "octocat", "type": "User" },
                "base": { "sha": "1111111111111111111111111111111111111111" },
                "head": { "sha": "2222222222222222222222222222222222222222" }
            },
            "repository": {
                "clone_url": "https://github.com/sashiko-dev/sashiko.git"
            }
        });

        let make_req = |payload: &serde_json::Value| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("x-github-event", "pull_request".parse().unwrap());
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/api/webhook/github")
                .header("x-github-event", "pull_request")
                .body(axum::body::Body::from(serde_json::to_vec(payload).unwrap()))
                .unwrap();
            (headers, request)
        };

        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let mut cross_provider = payload.clone();
        cross_provider["pull_request"]["html_url"] =
            serde_json::json!("https://gitlab.example/org/repo/-/merge_requests/42");
        let (headers, request) = make_req(&cross_provider);
        let response = forge_webhook(
            ConnectInfo(addr),
            State(state.clone()),
            Path("github".into()),
            headers,
            request,
        )
        .await
        .unwrap_err();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(db.lock_pending_fetch_queue().await.unwrap().is_none());

        let (headers, request) = make_req(&payload);
        let Json(resp) = forge_webhook(
            ConnectInfo(addr),
            State(state.clone()),
            Path("github".to_string()),
            headers,
            request,
        )
        .await
        .unwrap_or_else(|r| panic!("webhook failed with status {}", r.status()));
        assert_eq!(resp["status"], "accepted");

        let locked = db
            .lock_pending_fetch_queue()
            .await
            .unwrap()
            .expect("fetch_queue row should be persisted");
        assert_eq!(
            locked.repo_url,
            "https://github.com/sashiko-dev/sashiko.git"
        );
        assert_eq!(
            locked.commit_range,
            "1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
        );
        assert_eq!(
            locked.article_id,
            "mr-42-1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
        );
        assert_eq!(locked.mr_number, Some(42));
        assert!(
            db.mark_fetch_queue_done(locked.id, locked.locked_at)
                .await
                .unwrap()
        );

        db.conn
            .execute(
                "UPDATE patchsets SET status = 'Reviewed' WHERE mr_number = 42",
                (),
            )
            .await
            .unwrap();

        // Duplicate webhook redelivery after ingestion/review must not reset or re-enqueue.
        let (headers2, request2) = make_req(&payload);
        let Json(resp2) = forge_webhook(
            ConnectInfo(addr),
            State(state),
            Path("github".to_string()),
            headers2,
            request2,
        )
        .await
        .unwrap_or_else(|r| panic!("redelivery failed with status {}", r.status()));
        assert_eq!(resp2["status"], "accepted");
        assert!(db.lock_pending_fetch_queue().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_bug_security_api_filtering_sorting_and_reeval_action() {
        const SECRET: &str = "bug-sec-api-secret-12345678901234567890";
        let db_settings = crate::settings::DatabaseSettings {
            url: ":memory:".to_string(),
            token: String::new(),
        };
        let db = Arc::new(Database::new(&db_settings).await.unwrap());
        db.migrate().await.unwrap();

        let make_bug =
            |bugid: &str, title: &str, status: crate::db::BugLifecycleStatus| crate::db::NewBug {
                bugid: bugid.to_string(),
                title: title.to_string(),
                lifecycle_status: status,
                pipeline_state: crate::db::BugPipelineState::Succeeded,
                assignee: None,
                reporter: "sashiko".to_string(),
                reported_at: 1_762_345_000,
                discovered_in_patchset_id: None,
                discovered_in_patch_id: None,
                discovered_in_commit: None,
                source_ref: None,
                vector_json: None,
                duplicate_of_id: None,
                subsystems: vec![crate::db::AttributedSubsystem::from_maintainers(
                    "BTRFS FILE SYSTEM",
                )],
            };

        let crit_id = db
            .create_bug(&make_bug(
                "linux-sec-crit",
                "Remote heap OOB write",
                crate::db::BugLifecycleStatus::Open,
            ))
            .await
            .unwrap();
        let non_id = db
            .create_bug(&make_bug(
                "linux-sec-non",
                "Root module unload leak",
                crate::db::BugLifecycleStatus::Open,
            ))
            .await
            .unwrap();
        let _pend_id = db
            .create_bug(&make_bug(
                "linux-sec-pend",
                "Unevaluated open bug",
                crate::db::BugLifecycleStatus::Open,
            ))
            .await
            .unwrap();
        let _dismissed_id = db
            .create_bug(&make_bug(
                "linux-sec-dismissed",
                "Dismissed false positive",
                crate::db::BugLifecycleStatus::Dismissed,
            ))
            .await
            .unwrap();

        let vuln_eval = crate::security_eval::SecurityEvaluation::from_raw_output(
            crate::security_eval::RawSecurityEvaluationOutput {
                security_class: "vulnerability".to_string(),
                trust_boundary: Some("Network peer to host kernel".to_string()),
                attacker_model: Some("Unauthenticated remote client".to_string()),
                summary: "Unauthenticated network peer triggers kernel heap out-of-bounds write."
                    .to_string(),
                cvss_v4: Some(crate::security_eval::RawCvssV4Metrics {
                    av: "N".to_string(),
                    ac: "L".to_string(),
                    at: "N".to_string(),
                    pr: "N".to_string(),
                    ui: "N".to_string(),
                    vc: "H".to_string(),
                    vi: "H".to_string(),
                    va: "H".to_string(),
                    sc: "N".to_string(),
                    si: "N".to_string(),
                    sa: "N".to_string(),
                    ..Default::default()
                }),
                metric_justifications: Some(crate::security_eval::RawMetricJustifications {
                    exploitability: "Remote packet parsed before authentication.".to_string(),
                    vulnerable_system_impact: "Arbitrary kernel heap corruption.".to_string(),
                    subsequent_system_impact: "Host kernel only.".to_string(),
                }),
            },
            Some("deadbeef".to_string()),
            Some("cafebabe".to_string()),
        )
        .unwrap();
        assert!(
            db.record_bug_security_evaluation(
                crit_id,
                crate::db::SecurityEvaluationRecordParams {
                    evaluation: &vuln_eval,
                    logs: None,
                    tokens_in: Some(100),
                    tokens_out: Some(50),
                    tokens_cached: None,
                    release_lease: false,
                },
            )
            .await
            .unwrap()
        );

        let non_eval = crate::security_eval::SecurityEvaluation::from_raw_output(
            crate::security_eval::RawSecurityEvaluationOutput {
                security_class: "not_security".to_string(),
                trust_boundary: None,
                attacker_model: None,
                summary: "Requires CAP_SYS_MODULE root privileges during module teardown."
                    .to_string(),
                cvss_v4: None,
                metric_justifications: None,
            },
            None,
            None,
        )
        .unwrap();
        assert!(
            db.record_bug_security_evaluation(
                non_id,
                crate::db::SecurityEvaluationRecordParams {
                    evaluation: &non_eval,
                    logs: None,
                    tokens_in: None,
                    tokens_out: None,
                    tokens_cached: None,
                    release_lease: false,
                },
            )
            .await
            .unwrap()
        );

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.server.testing_mode = false;
        settings.server.jwt_secret = Some(SECRET.to_string());
        settings.server.acl.admins = vec!["operator@example.org".to_string()];
        settings.server.acl.security = vec!["sec-reader@example.org".to_string()];
        settings.server.read_only = false;
        let settings = Arc::new(settings);

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(
            settings,
            db.clone(),
            event_tx,
            fetch_tx,
            ServerOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let client = reqwest::Client::new();
        let token = |email: &str| {
            crate::auth::create_token(email, SECRET, Some("session".to_string()), 3600).unwrap()
        };
        let operator = token("operator@example.org");
        let sec_reader = token("sec-reader@example.org");

        // Sort descending by security_score: 9.3, 0.0, null.
        let sorted: serde_json::Value = client
            .get(format!(
                "http://{}/api/bugs?lifecycle_status=open&sort_by=security_score&sort_order=desc",
                addr
            ))
            .header("Authorization", format!("Bearer {}", operator))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sorted_ids: Vec<&str> = sorted["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["bugid"].as_str().unwrap())
            .collect();
        assert_eq!(
            sorted_ids,
            vec!["linux-sec-crit", "linux-sec-non", "linux-sec-pend"]
        );

        // Filter min_security_score=7.0 -> only linux-sec-crit.
        let high_only: serde_json::Value = client
            .get(format!(
                "http://{}/api/bugs?lifecycle_status=open&min_security_score=7.0",
                addr
            ))
            .header("Authorization", format!("Bearer {}", operator))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(high_only["total"], 1);
        assert_eq!(high_only["items"][0]["bugid"], "linux-sec-crit");
        assert_eq!(high_only["items"][0]["security_score"], 9.3);
        assert_eq!(high_only["items"][0]["security_rating"], "Critical");
        assert_eq!(high_only["items"][0]["security_class"], "vulnerability");

        // Filter comma-separated security_class=not_security,hardening -> only linux-sec-non.
        let non_sec_only: serde_json::Value = client
            .get(format!(
                "http://{}/api/bugs?lifecycle_status=open&security_class=not_security,hardening",
                addr
            ))
            .header("Authorization", format!("Bearer {}", operator))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(non_sec_only["total"], 1);
        assert_eq!(non_sec_only["items"][0]["bugid"], "linux-sec-non");

        // Invalid filter inputs return 400 Bad Request.
        for bad_q in ["min_security_score=10.5", "security_class=bogus"] {
            let bad = client
                .get(format!("http://{}/api/bugs?{}", addr, bad_q))
                .header("Authorization", format!("Bearer {}", operator))
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "{}", bad_q);
        }

        // Comment-only principal (acl.security) cannot trigger evaluate_security.
        let denied_reeval = client
            .post(format!(
                "http://{}/api/bug/action?bugid=linux-sec-crit",
                addr
            ))
            .header("Authorization", format!("Bearer {}", sec_reader))
            .json(&serde_json::json!({
                "action": "evaluate_security",
                "reason": "Updated threat model"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied_reeval.status(), StatusCode::FORBIDDEN);

        // Dismissed bug rejects evaluate_security with 400 Bad Request.
        let bad_dismissed = client
            .post(format!(
                "http://{}/api/bug/action?bugid=linux-sec-dismissed",
                addr
            ))
            .header("Authorization", format!("Bearer {}", operator))
            .json(&serde_json::json!({ "action": "evaluate_security" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_dismissed.status(), StatusCode::BAD_REQUEST);

        // Operator queues evaluate_security and GET /api/bug reflects the queued state + full evaluation.
        let ok_reeval = client
            .post(format!(
                "http://{}/api/bug/action?bugid=linux-sec-crit",
                addr
            ))
            .header("Authorization", format!("Bearer {}", operator))
            .json(&serde_json::json!({
                "action": "evaluate_security",
                "reason": "Updated threat model"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_reeval.status(), StatusCode::OK);

        let detail: serde_json::Value = client
            .get(format!("http://{}/api/bug?bugid=linux-sec-crit", addr))
            .header("Authorization", format!("Bearer {}", operator))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["security_eval_requested"], true);
        assert_eq!(
            detail["security_evaluation"]["cvss_vector"],
            "CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N"
        );
        let audit_msgs: Vec<&str> = detail["evidence"]["activity"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "audit")
            .filter_map(|e| e["content"].as_str())
            .collect();
        assert!(
            audit_msgs
                .iter()
                .any(|m| m.contains("Security re-evaluation requested: Updated threat model"))
        );
    }

    #[tokio::test]
    async fn test_bugs_access_read_vs_read_write_and_path_overrides_endpoints() {
        let _guard = crate::maintainers::GLOBAL_INDEX_TEST_LOCK.lock().await;
        crate::maintainers::clear_global_maintainers();

        let maintainers_text = r#"
Maintainers List
===================

BTRFS FILE SYSTEM
M:	Chris Mason <clm@fb.com>
S:	Maintained
F:	fs/btrfs/

NETWORKING [GENERAL]
M:	David S. Miller <davem@davemloft.net>
S:	Maintained
F:	net/
"#;
        let mut index =
            crate::maintainers::MaintainersIndex::from_reader(maintainers_text.as_bytes()).unwrap();
        index.set_bugs_access(vec![
            crate::bugs_access::RawAccessGrant {
                section: Some("BTRFS FILE SYSTEM".into()),
                exclude_paths: vec!["fs/btrfs/tests/".into()],
                ..Default::default()
            },
            crate::bugs_access::RawAccessGrant {
                section: Some("BTRFS FILE SYSTEM".into()),
                read: vec!["btrfs-reader@example.org".into()],
                read_write: vec!["btrfs-rw@example.org".into()],
                ..Default::default()
            },
        ]);
        let index = Arc::new(index);
        crate::maintainers::init_global_maintainers(index.clone());

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.testing_mode = false;
        settings.server.read_only = false;
        settings.server.jwt_secret = Some("test-bugs-access-secret".to_string());
        settings.linux_bug.enabled = true;
        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let settings = Arc::new(settings);

        // Bug 1: fs/btrfs/inode.c (covered by BTRFS after exclude_paths).
        let mut visible_bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "linux-btrfs-visible",
            "title": "btrfs: uaf in inode"
        }))
        .unwrap();
        visible_bug.subsystems = index.attribute_files(["fs/btrfs/inode.c"]);
        let visible_id = db
            .create_bug_with_enrichment(
                &visible_bug,
                Some(&crate::db::NewBugEnrichment {
                    kind: "reproducer".to_string(),
                    tool: "test".to_string(),
                    created_at: 10,
                    content: Some("BTRFS_REPRO_MARKER".to_string()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();

        // Bug 2: fs/btrfs/tests/extent-io-tests.c (excluded by exclude_paths,
        // even though raw MAINTAINERS still matches BTRFS FILE SYSTEM).
        let mut excluded_bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "linux-btrfs-excluded",
            "title": "btrfs: test helper warning"
        }))
        .unwrap();
        excluded_bug.subsystems = index.attribute_files(["fs/btrfs/tests/extent-io-tests.c"]);
        let excluded_id = db.create_bug(&excluded_bug).await.unwrap();

        let (event_tx, _event_rx) = mpsc::channel(10);
        let (fetch_tx, _fetch_rx) = mpsc::channel(10);
        let app = build_router(settings, db, event_tx, fetch_tx, ServerOptions::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let secret = "test-bugs-access-secret";
        let reader_tok = crate::auth::create_token(
            "btrfs-reader@example.org",
            secret,
            Some("session".into()),
            3600,
        )
        .unwrap();
        let rw_tok =
            crate::auth::create_token("btrfs-rw@example.org", secret, Some("session".into()), 3600)
                .unwrap();
        let client = reqwest::Client::new();

        // 1. Read grantee lists BTRFS bugs (seeing only the non-excluded bug),
        //    sees subsystem counts, and reads full bug details + reproducers,
        //    with can_comment = false and can_manage = false.
        let list_body: serde_json::Value = client
            .get(format!("http://{}/api/bugs", addr))
            .header("Authorization", format!("Bearer {}", reader_tok))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_body["total"], 1);
        assert_eq!(list_body["items"][0]["bugid"], "linux-btrfs-visible");
        assert_eq!(
            list_body["items"][0]["subsystems"],
            serde_json::json!(["BTRFS FILE SYSTEM"])
        );

        let subs_body: serde_json::Value = client
            .get(format!(
                "http://{}/api/bugs/subsystems?lifecycle_status=new",
                addr
            ))
            .header("Authorization", format!("Bearer {}", reader_tok))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(subs_body.as_array().unwrap().len(), 1);
        assert_eq!(subs_body[0]["name"], "BTRFS FILE SYSTEM");
        assert_eq!(subs_body[0]["count"], 1);

        let detail_reader: serde_json::Value = client
            .get(format!("http://{}/api/bug?id={}", addr, visible_id))
            .header("Authorization", format!("Bearer {}", reader_tok))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail_reader["can_comment"], false);
        assert_eq!(detail_reader["can_manage"], false);
        assert!(
            detail_reader["evidence"]["activity"]
                .to_string()
                .contains("BTRFS_REPRO_MARKER")
        );

        // Excluded path bug returns 404 even by numeric id to BTRFS grantees.
        for tok in [&reader_tok, &rw_tok] {
            let excluded_resp = client
                .get(format!("http://{}/api/bug?id={}", addr, excluded_id))
                .header("Authorization", format!("Bearer {}", tok))
                .send()
                .await
                .unwrap();
            assert_eq!(excluded_resp.status(), StatusCode::NOT_FOUND);
        }

        // Read grantee is rejected with 403 on Comment and Close mutations.
        for payload in [
            serde_json::json!({ "action": "comment", "content": "nope" }),
            serde_json::json!({ "action": "close", "reason": "nope" }),
        ] {
            let resp = client
                .post(format!("http://{}/api/bug/action?id={}", addr, visible_id))
                .header("Authorization", format!("Bearer {}", reader_tok))
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        }

        // 2. Read-write grantee gets can_comment = true, can_manage = true,
        //    and succeeds on Comment and Close mutations.
        let detail_rw: serde_json::Value = client
            .get(format!("http://{}/api/bug?id={}", addr, visible_id))
            .header("Authorization", format!("Bearer {}", rw_tok))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail_rw["can_comment"], true);
        assert_eq!(detail_rw["can_manage"], true);

        let comment_ok = client
            .post(format!("http://{}/api/bug/action?id={}", addr, visible_id))
            .header("Authorization", format!("Bearer {}", rw_tok))
            .json(&serde_json::json!({ "action": "comment", "content": "triaged" }))
            .send()
            .await
            .unwrap();
        assert_eq!(comment_ok.status(), StatusCode::OK);

        let close_ok = client
            .post(format!("http://{}/api/bug/action?id={}", addr, visible_id))
            .header("Authorization", format!("Bearer {}", rw_tok))
            .json(&serde_json::json!({ "action": "close", "reason": "fixed" }))
            .send()
            .await
            .unwrap();
        assert_eq!(close_ok.status(), StatusCode::OK);

        crate::maintainers::clear_global_maintainers();
    }

    #[tokio::test]
    async fn test_prometheus_endpoints_metrics_token_and_bug_subsystem_acl() {
        let _guard = crate::maintainers::GLOBAL_INDEX_TEST_LOCK.lock().await;
        crate::maintainers::clear_global_maintainers();
        let maint = "Maintainers List\n===================\n\nBTRFS FILE SYSTEM\nM:\tbtrfs-maint@example.org\nS:\tMaintained\nF:\tfs/btrfs/\n\nNETWORKING [GENERAL]\nM:\tnet-maint@example.org\nS:\tMaintained\nF:\tnet/\n";
        let index =
            Arc::new(crate::maintainers::MaintainersIndex::from_reader(maint.as_bytes()).unwrap());
        crate::maintainers::init_global_maintainers(index.clone());

        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.testing_mode = false;
        settings.server.jwt_secret = Some("test-prom-jwt-secret".to_string());
        settings.server.metrics_token = Some("prom-scrape-secret-token".to_string());
        settings.server.acl.admins = vec!["admin@example.org".to_string()];
        settings.linux_bug.enabled = true;

        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();

        let now = chrono::Utc::now().timestamp();
        db.ensure_subsystem("netdev", "netdev@vger.kernel.org")
            .await
            .unwrap();
        db.flush_rollup_samples(
            now,
            &[crate::metrics::RollupSample {
                metric: "sashiko_messages_ingested_total",
                labels: vec![("source", "nntp")],
                delta: 42.0,
            }],
        )
        .await
        .unwrap();

        let mut btrfs_bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "linux-prom-btrfs",
            "title": "btrfs: deadlock"
        }))
        .unwrap();
        btrfs_bug.subsystems = index.attribute_files(["fs/btrfs/inode.c"]);
        let btrfs_id = db
            .create_bug_with_enrichment(&btrfs_bug, None)
            .await
            .unwrap();
        db.execute(
            "UPDATE bugs SET lifecycle_status = 'open', severity_int = 3 WHERE id = ?",
            libsql::params![btrfs_id],
        )
        .await
        .unwrap();

        let mut net_bug: crate::db::NewBug = serde_json::from_value(serde_json::json!({
            "bugid": "linux-prom-net",
            "title": "net: skb leak"
        }))
        .unwrap();
        net_bug.subsystems = index.attribute_files(["net/core/skbuff.c"]);
        let net_id = db.create_bug_with_enrichment(&net_bug, None).await.unwrap();
        db.execute(
            "UPDATE bugs SET lifecycle_status = 'open', severity_int = 4 WHERE id = ?",
            libsql::params![net_id],
        )
        .await
        .unwrap();

        let local_tok = crate::auth::LocalToken::generate().unwrap();
        let local_secret = local_tok.secret().to_string();
        let (tx, _rx) = mpsc::channel(4);
        let (ftx, _frx) = mpsc::channel(4);
        let app = build_router(
            Arc::new(settings),
            db.clone(),
            tx,
            ftx,
            ServerOptions {
                local_token: Some(local_tok),
                ..ServerOptions::default()
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::new();

        // 1. GET /metrics requires metrics_token when configured, and metrics_token
        //    is rejected on non-/metrics API routes.
        let unauth_m = client
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth_m.status(), StatusCode::UNAUTHORIZED);

        let wrong_m = client
            .get(format!("http://{addr}/metrics"))
            .header("Authorization", "Bearer wrong-token")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_m.status(), StatusCode::UNAUTHORIZED);

        let ok_m = client
            .get(format!("http://{addr}/metrics"))
            .header("Authorization", "Bearer prom-scrape-secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_m.status(), StatusCode::OK);
        let m_body = ok_m.text().await.unwrap();
        assert!(m_body.contains("sashiko_bugs_total"));
        assert!(!m_body.contains("BTRFS FILE SYSTEM"));

        let rejected_on_api = client
            .get(format!("http://{addr}/api/bugs"))
            .header("Authorization", "Bearer prom-scrape-secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(rejected_on_api.status(), StatusCode::UNAUTHORIZED);

        // 2. Anonymous and LocalToken callers see global bug totals & rollups,
        //    but zero sashiko_bugs_by_subsystem rows and no restricted section names.
        let q_tot: serde_json::Value = client
            .get(format!(
                "http://{addr}/api/v1/query?query=sum(sashiko_bugs_total{{status=\"open\"}})"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(q_tot["status"], "success");
        assert_eq!(q_tot["data"]["result"][0]["value"][1], "2");

        for hdr in [None, Some(format!("Bearer {local_secret}"))] {
            let mut req = client.get(format!(
                "http://{addr}/api/v1/query?query=sashiko_bugs_by_subsystem"
            ));
            if let Some(ref h) = hdr {
                req = req.header("Authorization", h);
            }
            let body: serde_json::Value = req.send().await.unwrap().json().await.unwrap();
            assert_eq!(body["data"]["result"].as_array().unwrap().len(), 0);
        }

        let anon_subs: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/label/subsystem/values"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let anon_list: Vec<String> = serde_json::from_value(anon_subs["data"].clone()).unwrap();
        assert_eq!(anon_list, vec!["netdev".to_string()]);

        // 3. BTRFS maintainer sees only BTRFS FILE SYSTEM; admin sees both.
        let btrfs_jwt = crate::auth::create_token(
            "btrfs-maint@example.org",
            "test-prom-jwt-secret",
            Some("session".into()),
            3600,
        )
        .unwrap();
        let btrfs_q: serde_json::Value = client
            .get(format!(
                "http://{addr}/api/v1/query?query=sashiko_bugs_by_subsystem{{facet=\"open\"}}"
            ))
            .header("Authorization", format!("Bearer {btrfs_jwt}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let btrfs_res = btrfs_q["data"]["result"].as_array().unwrap();
        assert_eq!(btrfs_res.len(), 1);
        assert_eq!(btrfs_res[0]["metric"]["subsystem"], "BTRFS FILE SYSTEM");
        assert_eq!(btrfs_res[0]["value"][1], "1");

        let admin_jwt = crate::auth::create_token(
            "admin@example.org",
            "test-prom-jwt-secret",
            Some("session".into()),
            3600,
        )
        .unwrap();
        let admin_q: serde_json::Value = client
            .post(format!("http://{addr}/api/v1/query"))
            .header("Authorization", format!("Bearer {admin_jwt}"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("query=sashiko_bugs_by_subsystem%7Bfacet%3D%22open%22%7D")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(admin_q["data"]["result"].as_array().unwrap().len(), 2);

        // 4. query_range and metadata succeed in O(1).
        let qr: serde_json::Value = client
            .get(format!(
                "http://{addr}/api/v1/query_range?query=sum(increase(sashiko_messages_ingested_total[1h]))&start={}&end={}&step=300s",
                now - 600,
                now
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(qr["status"], "success");
        assert_eq!(qr["data"]["resultType"], "matrix");

        // Historical instant query older than 48h falls back to the 1h tier after 5m reaping.
        let three_days_ago = ((now - 3 * 86_400) / 3600) * 3600 + 1800;
        db.flush_rollup_samples(
            three_days_ago,
            &[crate::metrics::RollupSample {
                metric: "sashiko_messages_ingested_total",
                labels: vec![("source", "nntp")],
                delta: 17.0,
            }],
        )
        .await
        .unwrap();
        db.reap_expired_rollups(now, 500).await.unwrap();
        let hist_q: serde_json::Value = client
            .get(format!(
                "http://{addr}/api/v1/query?query=sum(increase(sashiko_messages_ingested_total[1h]))&time={}",
                three_days_ago + 1800
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hist_q["status"], "success");
        assert_eq!(hist_q["data"]["result"][0]["value"][1], "17");

        // Batch endpoint executes mixed instant + range queries and enforces ACLs.
        let batch_resp: serde_json::Value = client
            .post(format!("http://{addr}/api/v1/query_batch"))
            .header("Authorization", format!("Bearer {btrfs_jwt}"))
            .json(&serde_json::json!({
                "queries": [
                    { "id": "btrfs", "query": "sashiko_bugs_by_subsystem{facet=\"open\"}" },
                    { "id": "hist", "query": "sum(increase(sashiko_messages_ingested_total[1h]))", "time": (three_days_ago + 1800).to_string() },
                    { "id": "rng", "query": "sum(increase(sashiko_messages_ingested_total[300s]))", "start": (now - 600).to_string(), "end": now.to_string(), "step": "300s" }
                ]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(batch_resp["status"], "success");
        assert_eq!(
            batch_resp["data"]["btrfs"]["result"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(batch_resp["data"]["hist"]["result"][0]["value"][1], "17");
        assert_eq!(batch_resp["data"]["rng"]["resultType"], "matrix");

        use crate::project::ProjectId;
        assert_eq!(
            release_tag_display_label(ProjectId::Linux, "v7.3").as_deref(),
            Some("v7.3")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Linux, "v7.4-rc1").as_deref(),
            Some("v7.4-rc1")
        );
        assert_eq!(release_tag_display_label(ProjectId::Linux, "v7.3.5"), None);
        assert_eq!(
            release_tag_display_label(ProjectId::Linux, "v6.18.64"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Linux, "v7.4-rc2"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Linux, "v7.3.1-rc1"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Linux, "release-1"),
            None
        );

        assert_eq!(
            release_tag_display_label(ProjectId::Sashiko, "v.0.9.0").as_deref(),
            Some("v.0.9.0")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Sashiko, "v0.10.0").as_deref(),
            Some("v0.10.0")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Sashiko, "v.0.9.5"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Sashiko, "v0.9.4"),
            None
        );

        assert_eq!(
            release_tag_display_label(ProjectId::Gcc, "releases/gcc-16.2.0").as_deref(),
            Some("gcc-16.2.0")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Gcc, "releases/gcc-16.2.1"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Gcc, "basepoints/gcc-17"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Gcc, "vendors/ARM/release-12.3.rel1"),
            None
        );

        assert_eq!(
            release_tag_display_label(ProjectId::Qemu, "v10.1.0").as_deref(),
            Some("v10.1.0")
        );
        assert_eq!(release_tag_display_label(ProjectId::Qemu, "v10.1.2"), None);
        assert_eq!(
            release_tag_display_label(ProjectId::Zephyr, "v4.3.0").as_deref(),
            Some("v4.3.0")
        );
        assert_eq!(release_tag_display_label(ProjectId::Zephyr, "v4.3.1"), None);
        assert_eq!(
            release_tag_display_label(ProjectId::E2fsprogs, "v1.47.2").as_deref(),
            Some("v1.47.2")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::E2fsprogs, "v1.47.2-rc1"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Llvm, "llvmorg-21.1.0").as_deref(),
            Some("llvmorg-21.1.0")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::Llvm, "llvmorg-21.1.0-rc1"),
            None
        );
        for tag in ["binutils-2_45", "binutils-2_45_1"] {
            assert_eq!(
                release_tag_display_label(ProjectId::BinutilsGdb, tag).as_deref(),
                Some(tag)
            );
        }
        assert_eq!(
            release_tag_display_label(ProjectId::BinutilsGdb, "binutils-2_45-branch"),
            None
        );
        assert_eq!(
            release_tag_display_label(ProjectId::BinutilsGdb, "gdb-16.3-release").as_deref(),
            Some("gdb-16.3-release")
        );
        assert_eq!(
            release_tag_display_label(ProjectId::BinutilsGdb, "gdb-16-branchpoint"),
            None
        );

        let meta_resp: serde_json::Value = client
            .get(format!("http://{addr}/api/v1/metadata"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(meta_resp["status"], "success");
        assert!(meta_resp["data"]["sashiko_messages_ingested_total"].is_array());

        // Unknown label names return an empty array without scanning stats_series.
        let unknown_lbl: serde_json::Value = client
            .get(format!(
                "http://{addr}/api/v1/label/nonexistent_label/values"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(unknown_lbl["status"], "success");
        assert_eq!(unknown_lbl["data"], serde_json::json!([]));

        // Oversized batch evaluation-point budget is rejected with 400 Bad Request.
        let big_batch: Vec<serde_json::Value> = (0..10)
            .map(|i| {
                serde_json::json!({
                    "id": format!("q{i}"),
                    "query": "sum(increase(sashiko_messages_ingested_total[1h]))",
                    "start": (now - 350 * 3600).to_string(),
                    "end": now.to_string(),
                    "step": "3600s"
                })
            })
            .collect();
        let batch_reject = client
            .post(format!("http://{addr}/api/v1/query_batch"))
            .json(&serde_json::json!({ "queries": big_batch }))
            .send()
            .await
            .unwrap();
        assert_eq!(batch_reject.status(), StatusCode::BAD_REQUEST);

        // Looping against the stats API trips per-IP rate limiting (429 Too Many Requests).
        let mut saw_429 = false;
        for _ in 0..40 {
            let r = client
                .get(format!("http://{addr}/api/v1/metadata"))
                .send()
                .await
                .unwrap();
            if r.status() == StatusCode::TOO_MANY_REQUESTS {
                assert!(r.headers().contains_key(axum::http::header::RETRY_AFTER));
                let body: serde_json::Value = r.json().await.unwrap();
                assert_eq!(body["errorType"], "rate_limited");
                saw_429 = true;
                break;
            }
        }
        assert!(
            saw_429,
            "expected 429 Too Many Requests when polling stats API in a loop"
        );

        // 5. EXPLAIN QUERY PLAN on stats_series + stats_rollups proves index seeks only.
        for sql in [
            "EXPLAIN QUERY PLAN SELECT id, metric, labels_json FROM stats_series WHERE metric IN ('sashiko_messages_ingested_total')",
            "EXPLAIN QUERY PLAN SELECT series_id, bucket_ts, value FROM stats_rollups WHERE series_id IN (1) AND resolution_secs = 300 AND bucket_ts >= 0 AND bucket_ts <= 9999999999",
        ] {
            let mut eqp = db.read_conn().query(sql, ()).await.unwrap();
            while let Some(r) = eqp.next().await.unwrap() {
                let detail: String = r.get(3).unwrap();
                assert!(
                    !detail.starts_with("SCAN "),
                    "unexpected full scan in rollup query plan: {detail}"
                );
            }
        }

        crate::maintainers::clear_global_maintainers();
    }

    #[test]
    fn test_extract_verified_caller_modes_and_validation() {
        let auth_user = crate::auth::AuthUser {
            email: "Jwt.User+tag@Example.COM".to_string(),
            iat: Some(1_700_000_000),
            sid: None,
            typ: None,
            max_bug_access: None,
        };

        // 1. Proxy-header mode (caller_identity_header = Some): canonicalizes,
        // strips +tag, and rejects duplicates/invalid/oversized/multi-value headers.
        let mut srv = crate::settings::ServerSettings {
            caller_identity_header: Some("X-Sashiko-Caller".to_string()),
            ..Default::default()
        };

        let mut h1 = axum::http::HeaderMap::new();
        h1.insert(
            "x-sashiko-caller",
            "Alice Example <Alice+ci1@Example.COM>".parse().unwrap(),
        );
        assert_eq!(
            extract_verified_caller(&srv, &h1, Some(&auth_user)),
            Ok(Some(VerifiedCaller {
                canonical: "alice@example.com".to_string(),
                raw_mailbox: "alice+ci1@example.com".to_string(),
            }))
        );

        // Missing header returns Ok(None) in Header mode (does not fall back to JWT).
        let empty = axum::http::HeaderMap::new();
        assert_eq!(
            extract_verified_caller(&srv, &empty, Some(&auth_user)),
            Ok(None)
        );

        // Duplicate header must fail closed with Err rather than picking first or Ok(None).
        let mut h_dup = axum::http::HeaderMap::new();
        h_dup.append("x-sashiko-caller", "a@example.com".parse().unwrap());
        h_dup.append("x-sashiko-caller", "b@example.com".parse().unwrap());
        assert!(extract_verified_caller(&srv, &h_dup, None).is_err());

        // Oversized (> 512 bytes) header rejected with Err.
        let big = format!("{}@example.com", "a".repeat(510));
        let mut h_big = axum::http::HeaderMap::new();
        h_big.insert("x-sashiko-caller", big.parse().unwrap());
        assert!(extract_verified_caller(&srv, &h_big, None).is_err());

        // Non-ASCII and control characters rejected with Err.
        let mut h_nonascii = axum::http::HeaderMap::new();
        h_nonascii.insert(
            "x-sashiko-caller",
            axum::http::HeaderValue::from_bytes("alice\u{00e9}@example.com".as_bytes()).unwrap(),
        );
        assert!(extract_verified_caller(&srv, &h_nonascii, None).is_err());

        // Multi-address / delimiter injection rejected with Err.
        for bad in [
            "a@example.com, b@example.com",
            "a@example.com; b@example.com",
            "<a@example.com> trailing",
            "a <b <c@example.com>>",
            "a@example.com <b@example.com>",
            "not-an-email",
            "   ",
        ] {
            let mut h = axum::http::HeaderMap::new();
            h.insert("x-sashiko-caller", bad.parse().unwrap());
            assert!(
                extract_verified_caller(&srv, &h, None).is_err(),
                "expected Err rejection for header value {bad:?}"
            );
        }

        // 2. Default mode (caller_identity_header = None) extracts from verified
        // AuthUser JWT session and ignores any proxy header.
        srv.caller_identity_header = None;
        assert_eq!(
            extract_verified_caller(&srv, &h1, Some(&auth_user)),
            Ok(Some(VerifiedCaller {
                canonical: "jwt.user@example.com".to_string(),
                raw_mailbox: "jwt.user+tag@example.com".to_string(),
            }))
        );
        assert_eq!(extract_verified_caller(&srv, &h1, None), Ok(None));
    }

    #[tokio::test]
    async fn test_submit_patch_header_caller_and_blocklist() {
        let mut settings = crate::settings::Settings::new().unwrap();
        settings.database.url = ":memory:".to_string();
        settings.server.host = "127.0.0.1".to_string();
        settings.server.caller_identity_header = Some("X-Sashiko-Caller".to_string());
        settings.server.acl.blocklist = vec![
            "blocked@example.com".to_string(),
            "alice+bot@example.com".to_string(),
        ];

        let db = Arc::new(Database::new(&settings.database).await.unwrap());
        db.migrate().await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (fetch_tx, _fetch_rx) = tokio::sync::mpsc::channel(8);
        let state = Arc::new(AppState {
            settings: Arc::new(settings),
            db,
            sender: tx,
            fetch_sender: fetch_tx,
            read_only: false,
            forge_registry: Arc::new(crate::forge::ForgeRegistry::new()),
            allow_all_submit: true,
            smtp_enabled: false,
            dry_run: true,
            local_token: None,
            email_worker_heartbeat: None,
            sign_in_link_rate_limiter: SignInLinkRateLimiter::new(),
            stats_timeline_cache: AsyncMapCache::new_bounded(Duration::from_secs(60), 128),
            stats_reviews_cache: AsyncCache::new(Duration::from_secs(60)),
            stats_tools_cache: AsyncCache::new(Duration::from_secs(60)),
            messages_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_count_cache: AsyncCache::new(Duration::from_secs(30)),
            patchsets_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            messages_homepage_cache: AsyncCache::new(Duration::from_secs(10)),
            bug_subsystems_cache: AsyncMapCache::new(Duration::from_secs(5)),
            pipeline_stats_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_state_gauges_cache: AsyncCache::new(Duration::from_secs(5)),
            stats_bug_facets_unrestricted_cache: AsyncCache::new(Duration::from_secs(15)),
            stats_rollup_sum_cache: AsyncMapCache::new_bounded(Duration::from_secs(30), 128),
            project_releases_cache: AsyncCache::new(Duration::from_secs(3600)),
            stats_api: StatsApiResources::new(),
        });

        let raw_mbox = "From: Author <author@example.org>\n\
Subject: [PATCH] mm: test caller identity\n\
Message-ID: <caller-test-1@example.org>\n\
Date: Mon, 1 Jan 2024 00:00:00 +0000\n\
\n\
diff --git a/foo.c b/foo.c\n\
--- a/foo.c\n\
+++ b/foo.c\n\
@@ -1 +1 @@\n\
-old\n\
+new\n";
        let body = serde_json::json!({
            "type": "inject",
            "raw": raw_mbox,
        })
        .to_string();

        // Allowed verified caller succeeds and propagates canonical submitter_email.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        headers.insert("x-sashiko-caller", "Alice+ci@Example.COM".parse().unwrap());
        let req = axum::extract::Request::builder()
            .method("POST")
            .uri("/api/submit")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let res = submit_patch(
            crate::auth::OptionalAuthUser(None),
            ConnectInfo("127.0.0.1:12345".parse().unwrap()),
            headers,
            State(state.clone()),
            req,
        )
        .await;
        assert!(res.is_ok(), "allowed caller should succeed");
        match rx.try_recv().expect("expected RawMboxSubmitted event") {
            Event::RawMboxSubmitted {
                submitter_email, ..
            } => assert_eq!(submitter_email.as_deref(), Some("alice@example.com")),
            other => panic!("unexpected event: {:?}", other),
        }

        // Blocklisted verified caller (even with +tag) is refused with 403.
        let mut blocked_headers = axum::http::HeaderMap::new();
        blocked_headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        blocked_headers.insert(
            "x-sashiko-caller",
            "Blocked+alias@Example.COM".parse().unwrap(),
        );
        let req = axum::extract::Request::builder()
            .method("POST")
            .uri("/api/submit")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let err = match submit_patch(
            crate::auth::OptionalAuthUser(None),
            ConnectInfo("127.0.0.1:12345".parse().unwrap()),
            blocked_headers,
            State(state.clone()),
            req,
        )
        .await
        {
            Ok(_) => panic!("blocklisted caller must be refused"),
            Err(resp) => resp,
        };
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(rx.try_recv().is_err(), "no event should be queued on 403");

        // A +tag-specific blocklist entry (alice+bot@example.com) must also match
        // the unstripped header mailbox even though canonicalize_email strips +bot.
        let mut tagged_block_headers = axum::http::HeaderMap::new();
        tagged_block_headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        tagged_block_headers.insert(
            "x-sashiko-caller",
            "Alice Bot <Alice+bot@Example.COM>".parse().unwrap(),
        );
        let req = axum::extract::Request::builder()
            .method("POST")
            .uri("/api/submit")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let err = match submit_patch(
            crate::auth::OptionalAuthUser(None),
            ConnectInfo("127.0.0.1:12345".parse().unwrap()),
            tagged_block_headers,
            State(state.clone()),
            req,
        )
        .await
        {
            Ok(_) => panic!("+tag blocklisted caller must be refused"),
            Err(resp) => resp,
        };
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(rx.try_recv().is_err(), "no event should be queued on 403");

        // Duplicate or malformed caller header must fail closed with 400
        // rather than downgrading to unattributed and bypassing blocklist.
        let mut dup_headers = axum::http::HeaderMap::new();
        dup_headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        dup_headers.append("x-sashiko-caller", "blocked@example.com".parse().unwrap());
        dup_headers.append("x-sashiko-caller", "alice@example.com".parse().unwrap());
        let req = axum::extract::Request::builder()
            .method("POST")
            .uri("/api/submit")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let err = match submit_patch(
            crate::auth::OptionalAuthUser(None),
            ConnectInfo("127.0.0.1:12345".parse().unwrap()),
            dup_headers,
            State(state),
            req,
        )
        .await
        {
            Ok(_) => panic!("duplicate caller header must be refused"),
            Err(resp) => resp,
        };
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert!(rx.try_recv().is_err(), "no event should be queued on 400");
    }
}

/// Whether the caller may exercise a capability.
///
/// The request's source address is deliberately not an input. A reverse proxy
/// terminates in front of the service and forwards from loopback, so the
/// address distinguishes nothing: a caller is trusted for what it can present,
/// not for where it appears to come from.
pub fn is_authorized(
    state: &std::sync::Arc<AppState>,
    headers: &axum::http::HeaderMap,
    auth: Option<&crate::auth::AuthUser>,
    perm: crate::settings::Permission,
) -> bool {
    // The blocklist is a revocation, so it outranks every bypass below it. It
    // can only match an address the caller actually presented; a blocklisted
    // person who omits their credential and presents the local token instead
    // has proved only that they share the server's machine, which grants no
    // authority over a bug.
    if let Some(user) = auth {
        if state.settings.server.acl.is_blocklisted(&user.email) {
            return false;
        }
        if user
            .sid
            .as_deref()
            .is_some_and(|sid| state.settings.server.acl.is_blocklisted(sid))
        {
            return false;
        }
        if user.typ.as_deref() == Some("api_token") {
            return false;
        }
    }
    if state.settings.server.testing_mode {
        return true;
    }
    if state.allow_all_submit {
        return true;
    }

    // A caller holding this process's token has read a file only the server's
    // own user can read. Nothing else about where the request came from is
    // consulted: the source address cannot distinguish a local caller from an
    // internet one a reverse proxy forwarded, so it is not evidence of
    // anything. Bug routes resolve their own principal and never call here.
    if presents_local_token(headers, state) && perm.granted_by_local_token() {
        return true;
    }

    if let Some(user) = auth {
        return state.settings.server.acl.has_permission(&user.email, perm);
    }

    false
}

/// Verified email identity extracted at the HTTP trust boundary.
///
/// Carries both the canonical (+tag-stripped) email stored in
/// `patchsets.submitter_email` and the unstripped lowercase mailbox so ACL
/// blocklist checks match both canonical and `+tag`-specific entries. Does
/// not grant ACL capabilities on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCaller {
    pub canonical: String,
    pub raw_mailbox: String,
}

impl VerifiedCaller {
    pub fn is_blocklisted(&self, acl: &crate::settings::AclSettings) -> bool {
        acl.is_blocklisted(&self.canonical) || acl.is_blocklisted(&self.raw_mailbox)
    }
}

const MAX_CALLER_IDENTITY_HEADER_LEN: usize = 512;

/// Single trust-boundary extractor for caller identity across HTTP handlers.
///
/// - When `server.caller_identity_header` is `Some(name)`: extracts strictly
///   from that single configured reverse-proxy header, returning `Ok(None)`
///   when absent (never falling back to JWT) and `Err(...)` when present but
///   duplicate, non-ASCII, containing control characters, oversized
///   (`> 512` bytes), multi-valued, or uncanonicalizable so callers fail
///   closed rather than silently bypassing blocklist checks.
/// - When `server.caller_identity_header` is `None`: extracts from the
///   already-verified `AuthUser` JWT session if present.
pub fn extract_verified_caller(
    server: &crate::settings::ServerSettings,
    headers: &axum::http::HeaderMap,
    auth_user: Option<&crate::auth::AuthUser>,
) -> Result<Option<VerifiedCaller>, &'static str> {
    if let Some(ref configured_header) = server.caller_identity_header {
        let header_name =
            axum::http::header::HeaderName::from_bytes(configured_header.trim().as_bytes())
                .map_err(|_| "invalid caller_identity_header configuration")?;
        let mut values = headers.get_all(&header_name).iter();
        let Some(first) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            debug!("Rejecting duplicate {} caller header", header_name);
            return Err("duplicate caller identity header");
        }
        let bytes = first.as_bytes();
        if bytes.len() > MAX_CALLER_IDENTITY_HEADER_LEN
            || bytes.iter().any(|b| !b.is_ascii() || b.is_ascii_control())
        {
            debug!("Rejecting malformed {} caller header bytes", header_name);
            return Err("malformed caller identity header bytes");
        }
        let raw = std::str::from_utf8(bytes)
            .map_err(|_| "invalid UTF-8 in caller identity header")?
            .trim();
        if raw.is_empty() || raw.contains([',', ';']) {
            debug!(
                "Rejecting empty or multi-value {} caller header",
                header_name
            );
            return Err("empty or multi-value caller identity header");
        }
        if let Some(gt_idx) = raw.find('>') {
            if !raw[gt_idx + 1..].trim().is_empty()
                || raw[..gt_idx].matches('<').count() != 1
                || raw[..gt_idx]
                    .split_once('<')
                    .is_some_and(|(display, _)| display.contains('@'))
            {
                debug!(
                    "Rejecting trailing or ambiguous angle brackets in {} caller header",
                    header_name
                );
                return Err("ambiguous angle brackets in caller identity header");
            }
        } else if raw.contains('<') {
            return Err("unclosed angle bracket in caller identity header");
        }
        let canonical = crate::patch::canonicalize_email(raw)
            .ok_or("uncanonicalizable caller identity header")?;
        let raw_mailbox = crate::patch::extract_email(raw).to_ascii_lowercase();
        Ok(Some(VerifiedCaller {
            canonical,
            raw_mailbox,
        }))
    } else {
        Ok(auth_user.and_then(|u| {
            let canonical = crate::patch::canonicalize_email(&u.email)?;
            let raw_mailbox = crate::patch::extract_email(&u.email).to_ascii_lowercase();
            Some(VerifiedCaller {
                canonical,
                raw_mailbox,
            })
        }))
    }
}

/// Whether the request carries the local operator token this process wrote.
///
/// The token shares the Authorization header with session JWTs, which is safe
/// because the two cannot be confused: a JWT never has the shape of a token,
/// and a token never carries the signature a JWT is accepted on.
pub(crate) fn presents_local_token(
    headers: &axum::http::HeaderMap,
    state: &std::sync::Arc<AppState>,
) -> bool {
    let Some(token) = state.local_token.as_ref() else {
        return false;
    };

    let mut values = headers.get_all(axum::http::header::AUTHORIZATION).iter();
    let Some(raw) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }

    raw.to_str()
        .ok()
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| token.matches(presented.trim()))
}

fn resolve_jwt_secret(state: &AppState) -> Option<String> {
    state
        .settings
        .server
        .jwt_secret
        .clone()
        .or_else(|| std::env::var("JWT_SECRET").ok())
}

fn extract_client_ip(
    addr: &std::net::SocketAddr,
    headers: &axum::http::HeaderMap,
) -> Option<std::net::IpAddr> {
    stats_rate_limit_client_ip(Some(*addr), headers)
        .parse::<std::net::IpAddr>()
        .ok()
        .or_else(|| Some(addr.ip()))
}

fn build_sign_in_link_email(
    email: &str,
    link: &str,
    base_url: &str,
    lifetime_seconds: i64,
    client_ip: Option<std::net::IpAddr>,
) -> String {
    let minutes = lifetime_seconds / 60;
    let ip_line = match client_ip {
        Some(ip) => format!("\n\nRequested from {}.", ip),
        None => String::new(),
    };
    format!(
        "Someone asked to sign in to Sashiko as {email}.\n\n\
         Open this link within {minutes} minutes to continue:\n\n\
         {link}\
         {ip_line}\n\n\
         If you did not ask to sign in, ignore this message. Nothing has\n\
         changed and nobody has gained access.\n\n\
         -- \n\
         Sashiko AI review · {base_url}"
    )
}

fn is_sign_in_eligible(
    email: &str,
    acl: &crate::settings::AclSettings,
    maintainers: Option<&crate::maintainers::MaintainersIndex>,
) -> bool {
    !email.is_empty()
        && !acl.is_blocklisted(email)
        && (acl.is_known_identity(email)
            || maintainers.is_some_and(|m| m.has_access_for_address(email)))
}

async fn is_sign_in_eligible_for_request(
    email: &str,
    acl: &crate::settings::AclSettings,
    smtp: Option<&crate::settings::SmtpSettings>,
    maintainers: Option<&crate::maintainers::MaintainersIndex>,
    db: &Database,
) -> bool {
    let trimmed = email.trim();
    if trimmed.is_empty() || acl.is_blocklisted(trimmed) {
        return false;
    }
    if is_sign_in_eligible(trimmed, acl, maintainers) {
        return true;
    }
    if !is_notifiable_address(acl, smtp, maintainers, trimmed) {
        return false;
    }
    match db.has_assigned_bug(trimmed).await {
        Ok(assigned) => assigned,
        Err(e) => {
            tracing::error!(
                "Database error checking bug assignment for sign-in eligibility: {}",
                e
            );
            false
        }
    }
}

use crate::db::SIGN_IN_LINK_LIFETIME_SECONDS;

async fn request_link(
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Result<StatusCode, StatusCode> {
    if let Some(secret) = resolve_jwt_secret(&state) {
        let payload: Option<RequestLinkRequest> = serde_json::from_slice(&body).ok();
        let email = payload.as_ref().map(|p| p.email.trim()).unwrap_or("");
        let lifetime = SIGN_IN_LINK_LIFETIME_SECONDS;

        let client_ip = extract_client_ip(&addr, &headers);
        let client_ip_str = client_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| addr.ip().to_string());
        let ip_ok = state
            .sign_in_link_rate_limiter
            .check_and_record_ip(&client_ip_str);

        let acl = &state.settings.server.acl;
        let maintainers = crate::maintainers::get_global_maintainers();
        let is_eligible = ip_ok
            && email.len() <= SIGN_IN_MAX_EMAIL_LEN
            && is_sign_in_eligible_for_request(
                email,
                acl,
                state.settings.smtp.as_ref(),
                maintainers.as_deref(),
                &state.db,
            )
            .await;

        let rate_ok = ip_ok
            && (!is_eligible
                || state
                    .sign_in_link_rate_limiter
                    .check_and_record_outbound(email));

        if is_eligible && rate_ok {
            let token = crate::auth::create_token(
                email,
                &secret,
                Some("sign_in_link".to_string()),
                lifetime.max(0) as u64,
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let base_url = state.settings.server.sign_in_base_url();
            let link = format!("{}/auth/verify#token={}", base_url, token);

            if state.settings.smtp.is_some() {
                let body = build_sign_in_link_email(email, &link, &base_url, lifetime, client_ip);
                let status = match &state.settings.smtp {
                    Some(s) if s.dry_run => "Dry-Run",
                    _ => "Pending",
                };
                state
                    .db
                    .insert_transactional_email(
                        crate::db::EmailKind::SignInLink,
                        status,
                        email,
                        &[],
                        "[sashiko] Your sign-in link",
                        &body,
                    )
                    .await
                    .map_err(|e| {
                        tracing::error!("Failed to queue sign-in email: {}", e);
                        StatusCode::INTERNAL_SERVER_ERROR
                    })?;
                tracing::info!("Queued sign-in link email for {}", email);
            } else if state.settings.server.log_sign_in_links {
                tracing::info!("SIGN-IN LINK REQUESTED for {}: {}", email, link);
            } else {
                // The link is a bearer credential, so it is not written to the
                // log by default. Without a transport there is nothing else to
                // do with it, which is worth saying plainly rather than
                // leaving the request looking like it succeeded.
                tracing::warn!(
                    "Sign-in link requested for {} but no SMTP transport is configured, \
                     so it could not be delivered. Set server.log_sign_in_links to print \
                     it to the log instead.",
                    email
                );
            }
        } else {
            if !rate_ok {
                tracing::warn!(
                    "Sign-in link request rate limit exceeded for address '{}' from IP '{}'",
                    email,
                    client_ip_str
                );
            }
            // Timing equalization: simulate token creation and DB roundtrip
            let _ = crate::auth::create_token(
                "timing-equalizer@sashiko.internal",
                &secret,
                Some("sign_in_link".to_string()),
                lifetime.max(0) as u64,
            );
            if state.settings.smtp.is_some() {
                let _ = state.db.read_conn().query("SELECT 1", ()).await;
            }
            tracing::debug!(
                "Ignored sign-in link request for ineligible or rate-limited address: {}",
                email
            );
        }

        Ok(StatusCode::OK)
    } else {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

const SESSION_TOKEN_LIFETIME_SECONDS: u64 = 30 * 24 * 3600;
const MAX_SESSION_LIFETIME_SECONDS: u64 = 365 * 24 * 3600;

const AUTH_VERIFY_PAGE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <meta name="referrer" content="no-referrer">
    <title>Signing in - Sashiko</title>
    <style>
        body { font-family: system-ui, -apple-system, sans-serif; margin: 3rem auto; max-width: 32rem; padding: 0 1rem; color: #24292f; }
        .err { color: #b71c1c; }
    </style>
</head>
<body>
    <p id="status">Signing in to Sashiko...</p>
    <script>
        (async function () {
            const statusEl = document.getElementById('status');
            const hashParams = new URLSearchParams(window.location.hash.replace(/^#/, ''));
            const queryParams = new URLSearchParams(window.location.search);
            const token = hashParams.get('token') || queryParams.get('token');
            window.history.replaceState({}, document.title, '/auth/verify');
            if (!token) {
                statusEl.className = 'err';
                statusEl.textContent = 'Missing sign-in token.';
                return;
            }
            try {
                const res = await fetch('/api/auth/verify', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json' },
                    body: JSON.stringify({ token }),
                });
                if (!res.ok) {
                    statusEl.className = 'err';
                    statusEl.textContent = res.status === 403
                        ? 'Sign-in rejected: this account is not authorized or is blocked.'
                        : 'Sign-in link is invalid, already used, or has expired.';
                    return;
                }
                const data = await res.json();
                if (!data.token) {
                    statusEl.className = 'err';
                    statusEl.textContent = 'Sign-in failed: no session token returned.';
                    return;
                }
                let user = 'Authorized User';
                try {
                    const parts = data.token.split('.');
                    if (parts.length === 3) {
                        const b64 = parts[1].replace(/-/g, '+').replace(/_/g, '/');
                        const payload = JSON.parse(atob(b64));
                        if (payload && payload.sub) user = payload.sub;
                    }
                } catch (_) {}
                try {
                    localStorage.setItem('sashiko_session_token', data.token);
                    localStorage.setItem('sashiko_session_email', user);
                } catch (_) {}
                window.location.replace('/');
            } catch (_) {
                statusEl.className = 'err';
                statusEl.textContent = 'Network error while completing sign-in.';
            }
        })();
    </script>
</body>
</html>
"#;

async fn serve_auth_verify_page() -> axum::response::Response {
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/html; charset=utf-8",
            ),
            (axum::http::header::REFERRER_POLICY, "no-referrer"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (axum::http::header::X_FRAME_OPTIONS, "DENY"),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'",
            ),
        ],
        AUTH_VERIFY_PAGE_HTML,
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct VerifyLinkBody {
    token: String,
}

async fn verify_sign_in_token(
    state: &Arc<AppState>,
    token: &str,
) -> Result<axum::response::Response, (StatusCode, &'static str)> {
    let Some(secret) = resolve_jwt_secret(state) else {
        return Err((StatusCode::NOT_IMPLEMENTED, "JWT not configured"));
    };
    let claims = crate::auth::verify_token(token, &secret)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid sign-in link"))?;
    if claims.typ.as_deref() != Some("sign_in_link") {
        return Err((StatusCode::UNAUTHORIZED, "Invalid token type"));
    }
    if state.settings.server.acl.is_blocklisted(&claims.sub) {
        return Err((StatusCode::FORBIDDEN, "User is blocklisted"));
    }

    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(token.as_bytes());
    let mut token_hash = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut token_hash, "{byte:02x}");
    }
    // Retain consumed token rows past jsonwebtoken's default 60-second `exp`
    // validation leeway so a consumed JWT can never be replayed during leeway.
    const JWT_EXP_LEEWAY_BUFFER_SECONDS: i64 = 120;
    let now = chrono::Utc::now().timestamp();
    let expires_at = i64::try_from(claims.exp)
        .unwrap_or(now + SIGN_IN_LINK_LIFETIME_SECONDS)
        .saturating_add(JWT_EXP_LEEWAY_BUFFER_SECONDS)
        .max(now.saturating_add(JWT_EXP_LEEWAY_BUFFER_SECONDS));
    let first_use = state
        .db
        .consume_sign_in_token(&token_hash, expires_at, now)
        .await
        .map_err(|e| {
            error!("Failed to record sign-in token consumption: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to verify sign-in link",
            )
        })?;
    if !first_use {
        return Err((StatusCode::UNAUTHORIZED, "Sign-in link already used"));
    }

    let session_token = crate::auth::create_token(
        &claims.sub,
        &secret,
        Some("session".to_string()),
        SESSION_TOKEN_LIFETIME_SECONDS,
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create session",
        )
    })?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "token": session_token })),
    )
        .into_response())
}

async fn verify_link(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<VerifyLinkQuery>,
) -> Result<axum::response::Response, (StatusCode, &'static str)> {
    verify_sign_in_token(&state, &query.token).await
}

async fn verify_link_post(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(body): Json<VerifyLinkBody>,
) -> Result<axum::response::Response, (StatusCode, &'static str)> {
    verify_sign_in_token(&state, &body.token).await
}

async fn refresh_token(
    auth: crate::auth::OptionalAuthUser,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, &'static str)> {
    if let Some(secret) = resolve_jwt_secret(&state) {
        if let Some(user) = auth.0 {
            if user.typ.as_deref() != Some("session") {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Only interactive session tokens can be refreshed",
                ));
            }
            if state.settings.server.acl.is_blocklisted(&user.email)
                || user
                    .sid
                    .as_deref()
                    .is_some_and(|sid| state.settings.server.acl.is_blocklisted(sid))
            {
                return Err((StatusCode::FORBIDDEN, "User is blocklisted"));
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("Time went backwards")
                .as_secs();

            if let Some(iat) = user.iat
                && now.saturating_sub(iat) > MAX_SESSION_LIFETIME_SECONDS
            {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "Session has reached maximum lifetime (1 year). Please log in again.",
                ));
            }

            let session_token = crate::auth::create_token_with_session(
                &user.email,
                &secret,
                Some("session".to_string()),
                SESSION_TOKEN_LIFETIME_SECONDS,
                user.iat,
                user.sid,
            )
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to create session",
                )
            })?;
            Ok(Json(serde_json::json!({ "token": session_token })))
        } else {
            Err((StatusCode::UNAUTHORIZED, "Missing or invalid token"))
        }
    } else {
        Err((StatusCode::NOT_IMPLEMENTED, "JWT not configured"))
    }
}

async fn create_auth_token(
    headers: axum::http::HeaderMap,
    auth: crate::auth::OptionalAuthUser,
    OptionalPrincipal(principal): crate::access::OptionalPrincipal,
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Result<Json<serde_json::Value>, axum::response::Response> {
    let is_local_operator = presents_local_token(&headers, &state);
    let (caller_email, is_operator) = match auth.0.as_ref() {
        Some(user) => {
            if user.typ.as_deref() != Some("session") {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Only interactive sessions may mint API tokens",
                )
                    .into_response());
            }
            if state.settings.server.acl.is_blocklisted(&user.email)
                || user
                    .sid
                    .as_deref()
                    .is_some_and(|sid| state.settings.server.acl.is_blocklisted(sid))
            {
                return Err((StatusCode::FORBIDDEN, "Caller is blocklisted").into_response());
            }
            (
                user.email.as_str(),
                principal.is_operator() || is_local_operator,
            )
        }
        None if is_local_operator => ("", true),
        None => {
            return Err((StatusCode::UNAUTHORIZED, "Authentication required").into_response());
        }
    };
    let secret = resolve_jwt_secret(&state)
        .ok_or_else(|| (StatusCode::NOT_IMPLEMENTED, "JWT not configured").into_response())?;

    use axum::extract::FromRequest;
    let Json(req) = Json::<CreateApiTokenRequest>::from_request(request, &state)
        .await
        .map_err(IntoResponse::into_response)?;

    let target_email = match req.email.as_deref().map(str::trim) {
        Some(email) if !email.is_empty() && !email.eq_ignore_ascii_case(caller_email) => {
            if !is_operator {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Only operators may mint tokens for another address",
                )
                    .into_response());
            }
            email
        }
        _ => caller_email,
    };

    if target_email.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Target email address is required").into_response());
    }
    if state.settings.server.acl.is_blocklisted(target_email) {
        return Err((StatusCode::FORBIDDEN, "Target user is blocklisted").into_response());
    }

    let raw_access = req.max_bug_access.as_deref().unwrap_or("read");
    let level = crate::access::BugAccess::parse(raw_access).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "Invalid max_bug_access; expected none, read, comment, or manage",
        )
            .into_response()
    })?;
    let canonical_access = match level {
        crate::access::BugAccess::Read => "read",
        crate::access::BugAccess::Comment => "comment",
        crate::access::BugAccess::Manage => "manage",
        crate::access::BugAccess::None => "none",
    };

    let expires_in_days = req.expires_in_days.unwrap_or(30);
    if !(1..=90).contains(&expires_in_days) {
        return Err((
            StatusCode::BAD_REQUEST,
            "expires_in_days must be between 1 and 90",
        )
            .into_response());
    }

    let token = crate::auth::create_api_token(
        target_email,
        &secret,
        expires_in_days * 86400,
        Some(canonical_access.to_string()),
    )
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create API token",
        )
            .into_response()
    })?;
    let token_id = crate::auth::verify_token(&token, &secret)
        .ok()
        .and_then(|c| c.sid);

    Ok(Json(serde_json::json!({
        "token": token,
        "token_id": token_id,
        "email": target_email,
        "max_bug_access": canonical_access,
        "expires_in_days": expires_in_days,
    })))
}

#[cfg(test)]
mod private_report_redaction_regressions {
    use super::*;
    #[test]
    fn top_level_post_verification_dismissal_redacts_linked_records() {
        let mut output = serde_json::json!({"findings":[],"dismissed_concerns":[
            {"id":"PVD1","source_ids":["I1"],"raw_source_ids":["C2"],"cluster_ids":["G2"],"description":"Private dismissal"}],
            "review_map":{"verification":{"inconclusive_concerns":[{"id":"I1","preexisting":true}]},
                "raw_concerns":[{"id":"C2","description":"Linked private raw"}],
                "deduplicated_clusters":[{"id":"G2","source_ids":["C2"],"concerns":[{"id":"C2","description":"Linked private raw"}]}],
                "threads":[{"post_verification_id":"PVD1","outcome":"dismissed","title":"Linked private thread"}]}});
        let ids = collect_private_preexisting_ids(output.as_object().unwrap());
        assert!(ids.inconclusive_ids.contains("I1"));
        assert!(ids.verdict_ids.contains("PVD1"));
        assert!(ids.raw_ids.contains("C2"));
        assert!(ids.cluster_ids.contains("G2"));
        redact_review_output_json(&mut output);
        assert!(output["dismissed_concerns"].as_array().unwrap().is_empty());
        assert!(
            output["review_map"]["raw_concerns"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            output["review_map"]["deduplicated_clusters"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            output["review_map"]["threads"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn top_level_preexisting_dismissal_redacts_source_inconclusive() {
        let mut output = serde_json::json!({"findings":[],"dismissed_concerns":[
            {"id":"PVD1","preexisting":true,"source_ids":["I1"],"description":"Private dismissal"}],
            "review_map":{"verification":{"inconclusive_concerns":[{"id":"I1","preexisting":false,
                "raw_source_ids":["C1"],"cluster_ids":["G1"]}]},
                "raw_concerns":[{"id":"C1","description":"Linked private raw"}]}});
        let ids = collect_private_preexisting_ids(output.as_object().unwrap());
        assert!(ids.verdict_ids.contains("PVD1"));
        assert!(ids.inconclusive_ids.contains("I1"));
        redact_review_output_json(&mut output);
        assert!(output["dismissed_concerns"].as_array().unwrap().is_empty());
        assert!(
            output["review_map"]["verification"]["inconclusive_concerns"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            output["review_map"]["raw_concerns"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn invalid_patch_summary_provenance_clears_reports() {
        for provenance in [
            serde_json::json!({"project":"linux","stages":[{"name":"summary","skipped":false,"error":null}]}),
            serde_json::json!({"project":"sashiko","stages":[{"name":"summary","skipped":true,"error":null}]}),
            serde_json::json!({"project":"sashiko","stages":[{"name":"summary","skipped":false,"error":"failed"}]}),
        ] {
            let output = serde_json::json!({"findings":[{"id":"VF1","preexisting":true,"problem":"Private finding"}],
                "summary":"Private summary","review_inline":"Private report","review_map":provenance});
            let mut review = serde_json::json!({"output":output.to_string(),"summary":"Private outer summary","inline_review":"Private outer report"});
            redact_review_private_preexisting(&mut review, false);
            assert!(review["summary"].is_null());
            assert!(review["inline_review"].is_null());
            assert!(!review.to_string().contains("Private"));
        }
    }
    #[test]
    fn sensitive_non_json_and_missing_findings_clear_reports() {
        let mut review = serde_json::json!({"output":"broken {\"bugid\":\"linux-private\"}","summary":"Private summary","inline_review":"Private report"});
        redact_review_private_preexisting(&mut review, false);
        assert!(review["output"].is_null());
        assert!(review["summary"].is_null());
        assert!(review["inline_review"].is_null());
        let mut output = serde_json::json!({"summary":"Private summary","review_inline":"Private report",
            "review_map":{"post_verification":{"findings":[{"id":"PVF1","preexisting":true,"problem":"Private finding"}]}}});
        let result = redact_review_output_json(&mut output);
        assert!(result.summary_removed && result.inline_review_removed);
        assert_eq!(output["summary"], "");
        assert_eq!(output["review_inline"], "");
    }
}
