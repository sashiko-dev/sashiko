use anyhow::Result;
use async_trait::async_trait;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use super::{
    AiProvider, AiProviderDecorator, AiRequest, AiResponse, AiResponseProvenance, CacheStats,
    ProviderCapabilities, ReasoningEffort, get_log_prefix,
};

/// A date as the workflows' system prompts state it ("%A, %B %d, %Y").
static PROMPT_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:Mon|Tues|Wednes|Thurs|Fri|Satur|Sun)day, [A-Z][a-z]+ \d{2}, \d{4}\b").unwrap()
});

pub struct ResponseCacheStore {
    conn: libsql::Connection,
    session_start: i64,
    hits_this: AtomicU64,
    hits_prev: AtomicU64,
    tokens_saved_this: AtomicU64,
    tokens_saved_prev: AtomicU64,
}

pub struct CachingAiProvider {
    inner: Arc<dyn AiProvider>,
    store: Arc<ResponseCacheStore>,
    replay: bool,
    resume: bool,
    response_provenance: Arc<Mutex<HashMap<uuid::Uuid, (AiResponseProvenance, Instant)>>>,
}

const MAX_RECORDED_STAGES: usize = 4096;
const RESPONSE_PROVENANCE_IDLE_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const CACHE_PROVENANCE_KEY: &str = "_sashiko_response_provenance";

// A resume miss can serialize several copies of a full conversation.
// Bound CPU and memory independently of the much larger network limit.
const CACHE_WORKERS: usize = 4;
static CACHE_SLOTS: Semaphore = Semaphore::const_new(CACHE_WORKERS);

async fn cache_work<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    cache_work_with_slots(&CACHE_SLOTS, work).await
}

async fn cache_work_with_slots<T: Send + 'static>(
    slots: &'static Semaphore,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let permit = slots.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || {
        // A cancelled caller must not free the slot while the job still runs.
        let _permit = permit;
        work()
    })
    .await?)
}

impl CachingAiProvider {
    fn needs_live_agent(&self, request: &AiRequest) -> bool {
        self.inner.uses_agent_tools()
            && (request
                .tools
                .as_ref()
                .is_some_and(|tools| !tools.is_empty())
                || request
                    .messages
                    .iter()
                    .any(|message| message.role == crate::ai::AiRole::Assistant))
    }

    pub async fn new(inner: Arc<dyn AiProvider>, cache_path: &str, ttl_days: u64) -> Result<Self> {
        let db = libsql::Builder::new_local(cache_path).build().await?;
        let conn = db.connect()?;

        let _ = conn
            .query("PRAGMA journal_mode=WAL;", ())
            .await?
            .next()
            .await;
        let _ = conn
            .query("PRAGMA busy_timeout = 5000;", ())
            .await?
            .next()
            .await;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS response_cache (
                request_hash TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                request_json TEXT NOT NULL,
                response_json TEXT NOT NULL,
                tokens_saved INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_response_cache_provider_model
                ON response_cache (provider, model);
            -- Without this index, deleting expired rows on every open reads
            -- the whole table.
            CREATE INDEX IF NOT EXISTS idx_response_cache_created_at
                ON response_cache (created_at);",
        )
        .await?;

        let cutoff = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
            - ttl_days as i64 * 86400;
        let result = conn
            .execute(
                "DELETE FROM response_cache WHERE created_at < ?",
                libsql::params![cutoff],
            )
            .await;
        if let Ok(reaped) = result
            && reaped > 0
        {
            info!(
                "Response cache: reaped {} expired entries (>{} days old)",
                reaped, ttl_days
            );
        }

        let session_start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        info!("Response cache enabled ({})", cache_path);

        let store = Arc::new(ResponseCacheStore {
            conn,
            session_start,
            hits_this: AtomicU64::new(0),
            hits_prev: AtomicU64::new(0),
            tokens_saved_this: AtomicU64::new(0),
            tokens_saved_prev: AtomicU64::new(0),
        });

        Ok(Self {
            inner,
            store,
            replay: true,
            resume: false,
            response_provenance: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Records every answer and serves none, so a run that asks the model
    /// afresh still leaves its answers for a later run to replay.
    pub fn record_only(mut self) -> Self {
        self.replay = false;
        self
    }

    pub fn with_resume(mut self, resume: bool) -> Self {
        self.resume = resume;
        self
    }

    fn canonical_request_json(request: &AiRequest) -> String {
        let mut val = serde_json::to_value(request).unwrap_or_default();
        // Strip nondeterministic fields
        if let serde_json::Value::Object(ref mut map) = val {
            map.remove("context_tag");
            // Keep the pre-fallback key for normal SessionRunner turns.
            // Requests without an ID cannot use a fallback response.
            if request.conversation_id.is_none() {
                map.insert("fallback_eligible".to_string(), false.into());
            }
            map.remove("conversation_id");
            // The system prompt's date would make every day's keys differ. Only
            // the first date is today's: a later one is part of the patch.
            if let Some(system) = map.get_mut("system")
                && let Some(text) = system.as_str()
            {
                *system = PROMPT_DATE.replace(text, "<date>").into();
            }
        }
        super::scrub_thought_signatures(&mut val);
        // Restore deterministic object order even with preserve_order.
        val.sort_all_objects();
        serde_json::to_string(&val).unwrap_or_default()
    }

    fn compute_cache_key_for_identity(
        identity: &str,
        canonical: &str,
        transport: Option<&str>,
    ) -> String {
        // The model and the provider's own knobs never appear in the request,
        // so hash them alongside it. Without them a raised reasoning effort
        // replays the answer recorded at the lower one.
        let mut hasher = Sha256::new();
        hasher.update(identity.as_bytes());
        hasher.update(b"\0");
        hasher.update(canonical.as_bytes());
        // Resume probes identities from other providers, including older
        // database entries. Scope every probe to the current transport,
        // never to a tag parsed from a configurable model or knob.
        if let Some(transport) = transport {
            hasher.update(b"\0");
            hasher.update(transport.as_bytes());
        }
        let hash = hasher.finalize();
        hash.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[cfg(test)]
    fn compute_cache_key(&self, request: &AiRequest) -> String {
        let canonical = Self::canonical_request_json(request);
        Self::compute_cache_key_for_identity(
            &self.inner.cache_identity(),
            &canonical,
            self.inner.cache_transport(),
        )
    }

    async fn primary_key(&self, request: Arc<AiRequest>) -> Result<(String, String)> {
        let identity = self.inner.cache_identity();
        let transport = self.inner.cache_transport();
        cache_work(move || {
            let canonical = Self::canonical_request_json(&request);
            let hash = Self::compute_cache_key_for_identity(&identity, &canonical, transport);
            (hash, canonical)
        })
        .await
    }

    fn candidate_canonicals(mut request: AiRequest, canonical: String) -> Vec<String> {
        let efforts = [
            None,
            Some(ReasoningEffort::Low),
            Some(ReasoningEffort::Medium),
            Some(ReasoningEffort::High),
        ];
        let original = request.reasoning_effort;
        let mut canonicals = vec![canonical];
        for effort in efforts {
            if effort != original {
                request.reasoning_effort = effort;
                canonicals.push(Self::canonical_request_json(&request));
            }
        }
        canonicals
    }

    fn strip_response_thought_signatures(resp: &mut AiResponse) {
        resp.thought_signature = None;
        if let Some(ref mut calls) = resp.tool_calls {
            for call in calls {
                call.thought_signature = None;
            }
        }
    }

    async fn query_cache_row(
        &self,
        hash: &str,
    ) -> Result<Option<(String, String, i64, i64, String)>> {
        let mut rows = self
            .store
            .conn
            .query(
                "SELECT response_json, model, tokens_saved, created_at FROM response_cache WHERE request_hash = ?",
                libsql::params![hash.to_string()],
            )
            .await?;
        if let Some(row) = rows.next().await? {
            let response_json: String = row.get(0)?;
            let model: String = row.get(1)?;
            let tokens_saved: i64 = row.get(2)?;
            let created_at: i64 = row.get(3)?;
            return Ok(Some((
                response_json,
                model,
                tokens_saved,
                created_at,
                hash[..12].to_string(),
            )));
        }
        Ok(None)
    }

    fn record_provenance(&self, request: &AiRequest, provenance: AiResponseProvenance) {
        if let Some(id) = request.conversation_id {
            let mut recorded = self
                .response_provenance
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if recorded.len() >= MAX_RECORDED_STAGES
                && !recorded.contains_key(&id)
                && let Some(oldest) = recorded
                    .iter()
                    .min_by_key(|(_, (_, last_used))| *last_used)
                    .map(|(id, _)| *id)
            {
                recorded.remove(&oldest);
            }
            recorded.insert(id, (provenance, Instant::now()));
        }
    }

    fn last_provenance(&self, request: &AiRequest) -> Option<AiResponseProvenance> {
        let id = request.conversation_id?;
        let mut recorded = self
            .response_provenance
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some((provenance, last_used)) = recorded.get_mut(&id)
            && last_used.elapsed() < RESPONSE_PROVENANCE_IDLE_TTL
        {
            *last_used = Instant::now();
            return Some(provenance.clone());
        }
        recorded.remove(&id);
        None
    }

    async fn candidate_resume_hashes(
        &self,
        request: Arc<AiRequest>,
        primary_hash: &str,
        canonical: String,
    ) -> Result<Vec<String>> {
        let started = Instant::now();
        let mut rows = self
            .store
            .conn
            .query("SELECT DISTINCT provider, model FROM response_cache", ())
            .await?;

        let mut pairs = Vec::new();
        while let Some(row) = rows.next().await? {
            let prov: String = row.get(0)?;
            let model: String = row.get(1)?;
            pairs.push((prov, model));
        }
        drop(rows);
        let catalog_ms = started.elapsed().as_millis();
        let pairs_count = pairs.len();

        let current_identity = self.inner.cache_identity();
        let current_model = self.inner.get_capabilities().model_name;

        let mut candidate_identities = vec![current_identity.clone()];
        let mut seen_identities = std::collections::HashSet::from([current_identity.clone()]);

        for (prov, other_model) in pairs {
            let candidates = [
                prov,
                current_identity.replacen(&current_model, &other_model, 1),
                other_model,
            ];
            for cand in candidates {
                if seen_identities.insert(cand.clone()) {
                    candidate_identities.push(cand);
                }
            }
        }

        let identities = candidate_identities.len();
        let transport = self.inner.cache_transport();
        let conversation = request.conversation_id;
        let primary_hash = primary_hash.to_owned();
        let (candidate_hashes, canonicals) = cache_work(move || {
            let canonicals = Self::candidate_canonicals(Arc::unwrap_or_clone(request), canonical);
            let mut hashes = Vec::new();
            let mut seen = std::collections::HashSet::from([primary_hash]);
            for identity in candidate_identities {
                for canonical in &canonicals {
                    let hash =
                        Self::compute_cache_key_for_identity(&identity, canonical, transport);
                    if seen.insert(hash.clone()) {
                        hashes.push(hash);
                    }
                }
            }
            (hashes, canonicals.len())
        })
        .await?;

        debug!(target: "sashiko::ai::cache", "cache_candidates {}", serde_json::json!({
            "conversation": conversation,
            "catalog_ms": catalog_ms,
            "build_ms": started.elapsed().as_millis().saturating_sub(catalog_ms),
            "pairs": pairs_count,
            "identities": identities,
            "canonicals": canonicals,
            "hashes": candidate_hashes.len(),
        }));

        Ok(candidate_hashes)
    }
}

#[async_trait]
impl AiProvider for CachingAiProvider {
    async fn prepare(&self) -> Result<()> {
        self.inner.prepare().await
    }

    async fn prepare_cache(&self) -> Result<()> {
        self.inner.prepare_cache().await
    }

    fn map_cached_inner(
        &self,
        decorator: &mut Option<AiProviderDecorator>,
    ) -> Option<Arc<dyn AiProvider>> {
        let f = decorator.take()?;
        Some(Arc::new(Self {
            inner: f(self.inner.clone()),
            store: self.store.clone(),
            replay: self.replay,
            resume: self.resume,
            response_provenance: self.response_provenance.clone(),
        }))
    }

    fn uses_agent_tools(&self) -> bool {
        self.inner.uses_agent_tools()
    }

    fn reports_agent_tool_usage(&self) -> bool {
        self.inner.reports_agent_tool_usage()
    }

    fn handles_warm_turn_gate(&self) -> bool {
        self.inner.handles_warm_turn_gate()
    }

    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        // A cached continuation would not advance the native conversation,
        // even when the remaining tool budget has reached zero.
        if self.needs_live_agent(&request) {
            if let Some(id) = request.conversation_id {
                self.response_provenance
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
            }
            return self.inner.generate_content(request).await;
        }
        if let Err(error) = self.inner.prepare_cache().await {
            if self.replay {
                return Err(error);
            }
            // Never record under a provisional identity or an older label.
            warn!(
                "{}Cannot prepare response cache identity; generating without recording: {}",
                get_log_prefix(),
                crate::utils::redact_secret(&format!("{error:#}"))
            );
            if let Some(id) = request.conversation_id {
                self.response_provenance
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .remove(&id);
            }
            return self.inner.generate_content(request).await;
        }
        let lookup_started = Instant::now();
        let request = Arc::new(request);
        let (hash, mut canonical) = self.primary_key(request.clone()).await?;
        let hash_prefix = &hash[..12];
        let key_ms = lookup_started.elapsed().as_millis();
        let mut primary_ms = 0;
        let mut candidate_build_ms = 0;
        let mut candidate_probe_ms = 0;
        let mut candidate_probes = 0;
        let report_lookup = |outcome: &'static str,
                             primary_ms: u128,
                             candidate_build_ms: u128,
                             candidate_probe_ms: u128,
                             candidate_probes: usize| {
            debug!(target: "sashiko::ai::cache", "cache_lookup {}", serde_json::json!({
                "conversation": request.conversation_id,
                "outcome": outcome,
                "elapsed_ms": lookup_started.elapsed().as_millis(),
                "key_ms": key_ms,
                "primary_ms": primary_ms,
                "candidate_build_ms": candidate_build_ms,
                "candidate_probe_ms": candidate_probe_ms,
                "candidate_probes": candidate_probes,
            }));
        };

        if self.replay {
            let mut is_cross_model = false;
            let primary_started = Instant::now();
            let mut cached_entry = self.query_cache_row(&hash).await?;
            primary_ms = primary_started.elapsed().as_millis();

            if cached_entry.is_none() && self.resume {
                let candidate_started = Instant::now();
                let candidate_hashes = self
                    .candidate_resume_hashes(request.clone(), &hash, std::mem::take(&mut canonical))
                    .await?;
                candidate_build_ms = candidate_started.elapsed().as_millis();
                let probe_started = Instant::now();
                for cand_hash in candidate_hashes {
                    candidate_probes += 1;
                    if let Some(entry) = self.query_cache_row(&cand_hash).await? {
                        cached_entry = Some(entry);
                        is_cross_model = true;
                        break;
                    }
                }
                candidate_probe_ms = probe_started.elapsed().as_millis();
            }

            if let Some((response_json, model, tokens_saved, created_at, hit_prefix)) = cached_entry
                && let Ok(mut resp) = serde_json::from_str::<AiResponse>(&response_json)
            {
                let provenance = serde_json::from_str::<serde_json::Value>(&response_json)
                    .ok()
                    .and_then(|value| value.get(CACHE_PROVENANCE_KEY).cloned())
                    .and_then(|value| serde_json::from_value::<AiResponseProvenance>(value).ok())
                    .unwrap_or_else(|| AiResponseProvenance {
                        answer_model: model.clone(),
                        usage_by_model: vec![(model, resp.usage.clone().unwrap_or_default())],
                    });
                if is_cross_model {
                    Self::strip_response_thought_signatures(&mut resp);
                }
                let (origin, total) = if created_at >= self.store.session_start {
                    self.store.hits_this.fetch_add(1, Ordering::Relaxed);
                    let t = self
                        .store
                        .tokens_saved_this
                        .fetch_add(tokens_saved as u64, Ordering::Relaxed)
                        + tokens_saved as u64;
                    ("this session", t)
                } else {
                    self.store.hits_prev.fetch_add(1, Ordering::Relaxed);
                    let t = self
                        .store
                        .tokens_saved_prev
                        .fetch_add(tokens_saved as u64, Ordering::Relaxed)
                        + tokens_saved as u64;
                    ("previous session", t)
                };
                debug!(
                    "Cache hit [{}] ({}) — {} tokens saved (total {}: {})",
                    hit_prefix, origin, tokens_saved, origin, total
                );
                if let Some(ref mut usage) = resp.usage {
                    // The hit serves the whole prompt from this cache, so all
                    // of it counts as cached.  cached_tokens is a breakdown
                    // of prompt_tokens rather than an addend.  The count
                    // recorded with the response covers this same prompt.
                    usage.cached_tokens = Some(usage.prompt_tokens);
                }
                self.record_provenance(&request, provenance);
                crate::metrics::inc_ai_cache_request(crate::metrics::CacheOutcome::Hit);
                report_lookup(
                    "hit",
                    primary_ms,
                    candidate_build_ms,
                    candidate_probe_ms,
                    candidate_probes,
                );
                return Ok(resp);
            }
        }

        crate::metrics::inc_ai_cache_request(crate::metrics::CacheOutcome::Miss);
        debug!("Cache miss [{}]", hash_prefix);
        report_lookup(
            "miss",
            primary_ms,
            candidate_build_ms,
            candidate_probe_ms,
            candidate_probes,
        );

        drop(canonical);
        let resp = self.inner.generate_content((*request).clone()).await?;

        let provenance = self.inner.response_provenance(&request).unwrap_or_else(|| {
            let model = self.inner.response_model(&request);
            AiResponseProvenance {
                answer_model: model.clone(),
                usage_by_model: vec![(model, resp.usage.clone().unwrap_or_default())],
            }
        });
        let response_model = provenance.answer_model.clone();
        let mut response_json = serde_json::to_value(&resp)?;
        if let serde_json::Value::Object(ref mut fields) = response_json {
            fields.insert(
                CACHE_PROVENANCE_KEY.to_string(),
                serde_json::to_value(&provenance)?,
            );
        }
        let response_json = serde_json::to_string(&response_json)?;
        self.record_provenance(&request, provenance);
        let cache_id = self.inner.cache_identity();
        let request_json = cache_work(move || serde_json::to_string(&*request)).await??;
        let tokens_saved = resp
            .usage
            .as_ref()
            .map(|u| u.prompt_tokens + u.completion_tokens)
            .unwrap_or(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let _ = self
            .store
            .conn
            .execute(
                "INSERT OR REPLACE INTO response_cache (request_hash, provider, model, request_json, response_json, tokens_saved, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                libsql::params![
                    hash,
                    cache_id,
                    response_model,
                    request_json,
                    response_json,
                    tokens_saved as i64,
                    now
                ],
            )
            .await;

        Ok(resp)
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        self.inner.get_capabilities()
    }

    fn cache_identity(&self) -> String {
        self.inner.cache_identity()
    }

    fn cache_transport(&self) -> Option<&'static str> {
        self.inner.cache_transport()
    }

    fn response_model(&self, request: &AiRequest) -> String {
        self.last_provenance(request)
            .map(|provenance| provenance.answer_model)
            .unwrap_or_else(|| self.inner.response_model(request))
    }

    fn response_provenance(&self, request: &AiRequest) -> Option<AiResponseProvenance> {
        self.last_provenance(request)
            .or_else(|| self.inner.response_provenance(request))
    }

    fn cache_stats(&self) -> Option<CacheStats> {
        Some(CacheStats {
            hits_this_session: self.store.hits_this.load(Ordering::Relaxed),
            hits_prev_session: self.store.hits_prev.load(Ordering::Relaxed),
            tokens_saved_this_session: self.store.tokens_saved_this.load(Ordering::Relaxed),
            tokens_saved_prev_session: self.store.tokens_saved_prev.load(Ordering::Relaxed),
        })
    }

    async fn checkpoint_conversation(
        &self,
        checkpoint: crate::ai::conversation::Checkpoint,
    ) -> anyhow::Result<()> {
        self.inner.checkpoint_conversation(checkpoint).await
    }

    fn close_conversation(&self, id: uuid::Uuid) {
        self.inner.close_conversation(id);
    }

    async fn forget(&self, request: &AiRequest) {
        if self.needs_live_agent(request) {
            return self.inner.forget(request).await;
        }
        if let Err(error) = self.inner.prepare_cache().await {
            warn!(
                "{}Cannot prepare response cache before forget: {error:#}",
                get_log_prefix()
            );
            return;
        }
        let owned = Arc::new(request.clone());
        let (hash, canonical) = match self.primary_key(owned.clone()).await {
            Ok(key) => key,
            Err(error) => {
                warn!(
                    "{}Cannot compute response cache key before forget: {error:#}",
                    get_log_prefix()
                );
                self.inner.forget(request).await;
                return;
            }
        };
        let mut hashes_to_delete = vec![hash];
        let prefix = get_log_prefix();
        if self.resume {
            match self
                .candidate_resume_hashes(owned, &hashes_to_delete[0], canonical)
                .await
            {
                Ok(cands) => hashes_to_delete.extend(cands),
                Err(e) => {
                    warn!(
                        "{}Failed to resolve candidate resume hashes to forget: {:#}",
                        prefix, e
                    );
                }
            }
        }
        for h in &hashes_to_delete {
            let result = self
                .store
                .conn
                .execute(
                    "DELETE FROM response_cache WHERE request_hash = ?",
                    libsql::params![h.clone()],
                )
                .await;
            match result {
                Ok(0) => debug!("{}Cache forget [{}]: nothing to forget", prefix, &h[..12]),
                Ok(_) => debug!("{}Cache forget [{}]", prefix, &h[..12]),
                Err(e) => warn!("{}Cache forget [{}] failed: {:#}", prefix, &h[..12], e),
            }
        }
        self.inner.forget(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::AiUsage;
    use crate::ai::ProviderCapabilities;
    use crate::ai::session::{LlmSession, SessionRunner, ValidationError};
    use serde_json::Value;

    struct AgentToolAnswers {
        calls: Arc<AtomicU64>,
        forgotten: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for AgentToolAnswers {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AiResponse {
                content: Some("answer".into()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn uses_agent_tools(&self) -> bool {
            true
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "agent-test".into(),
                context_window_size: 100_000,
            }
        }

        async fn forget(&self, _request: &AiRequest) {
            self.forgotten.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn agent_tools_bypass_cached_answers_and_forward_forget() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let forgotten = Arc::new(AtomicU64::new(0));
        let inner: Arc<dyn AiProvider> = Arc::new(AgentToolAnswers {
            calls: calls.clone(),
            forgotten: forgotten.clone(),
        });
        let cached: Arc<dyn AiProvider> = Arc::new(
            CachingAiProvider::new(inner, dir.path().join("cache.db").to_str().unwrap(), 30)
                .await
                .unwrap(),
        );
        let logged: Arc<dyn AiProvider> =
            Arc::new(super::super::logging_provider::LoggingProvider::new(cached));
        let limited: Arc<dyn AiProvider> = Arc::new(
            super::super::concurrency_limited_provider::ConcurrencyLimitedProvider::new(
                logged,
                Arc::new(tokio::sync::Semaphore::new(1)),
            ),
        );
        let backed: Arc<dyn AiProvider> =
            Arc::new(super::super::backoff_provider::BackoffProvider::new(
                limited,
                Arc::new(super::super::quota::QuotaManager::new()),
                None,
            ));
        let provider = Arc::new(crate::workflow::warm_gate::WarmTurnGateProvider::new(
            backed,
        ));
        assert!(provider.uses_agent_tools());

        let plain = AiRequest::default();
        provider.generate_content(plain.clone()).await.unwrap();
        provider.generate_content(plain).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let with_tool = AiRequest {
            tools: Some(vec![crate::ai::AiTool {
                name: "lookup".into(),
                description: "Read an item".into(),
                parameters: serde_json::json!({"type":"object"}),
            }]),
            ..Default::default()
        };
        provider.generate_content(with_tool.clone()).await.unwrap();
        provider.generate_content(with_tool.clone()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        provider.forget(&with_tool).await;
        assert_eq!(forgotten.load(Ordering::SeqCst), 1);
        let continued = AiRequest {
            messages: vec![
                serde_json::from_value(
                    serde_json::json!({"role":"assistant","content":"previous answer"}),
                )
                .unwrap(),
            ],
            ..Default::default()
        };
        provider.generate_content(continued.clone()).await.unwrap();
        provider.generate_content(continued.clone()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        provider.forget(&continued).await;
        assert_eq!(forgotten.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn live_agent_turn_clears_prior_cached_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let provider = CachingAiProvider::new(
            Arc::new(AgentToolAnswers {
                calls: calls.clone(),
                forgotten: Arc::new(AtomicU64::new(0)),
            }),
            dir.path().join("cache.db").to_str().unwrap(),
            30,
        )
        .await
        .unwrap();
        for tool_using in [false, true] {
            let first = AiRequest {
                conversation_id: Some(uuid::Uuid::new_v4()),
                ..Default::default()
            };
            provider.generate_content(first.clone()).await.unwrap();
            assert!(provider.last_provenance(&first).is_some());
            let mut next = first;
            if tool_using {
                next.tools = Some(vec![crate::ai::AiTool {
                    name: "lookup".into(),
                    description: "Read an item".into(),
                    parameters: serde_json::json!({"type":"object"}),
                }]);
            } else {
                next.messages.push(
                    serde_json::from_value(serde_json::json!({
                        "role":"assistant", "content":"prior turn"
                    }))
                    .unwrap(),
                );
            }
            let before = calls.load(Ordering::SeqCst);
            provider.generate_content(next.clone()).await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), before + 1);
            assert!(provider.response_provenance(&next).is_none());
        }
    }

    #[test]
    fn canonical_request_ignores_schema_key_order() {
        let canonical = |schema| {
            CachingAiProvider::canonical_request_json(&AiRequest {
                response_format: Some(crate::ai::AiResponseFormat::Json {
                    schema: Some(schema),
                }),
                ..Default::default()
            })
        };
        assert_eq!(
            canonical(serde_json::json!({"type":"object","properties":{}})),
            canonical(serde_json::json!({"properties":{},"type":"object"})),
        );
    }

    /// Answers every request with text the session below rejects, and counts
    /// how often it was actually asked.
    struct RejectedAnswers {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for RejectedAnswers {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AiResponse {
                content: Some("not json".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }
    }

    struct JsonSession;

    #[async_trait]
    impl LlmSession for JsonSession {
        type Output = Value;

        fn system_prompt(&self) -> String {
            "system".to_string()
        }

        fn initial_user_prompt(&self) -> String {
            "answer in JSON".to_string()
        }

        async fn call_tool(&mut self, _name: &str, _args: Value) -> Result<Value> {
            unreachable!("the session offers no tools")
        }

        fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
            serde_json::from_str(response.content.as_deref().unwrap_or(""))
                .map_err(|e| ValidationError::FormatViolation(e.to_string()))
        }
    }

    /// Calls a tool on its first turn, then answers with text the session
    /// rejects. Counts how often it was actually asked.
    struct ToolThenRejected {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for ToolThenRejected {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let has_tool_result = request
                .messages
                .iter()
                .any(|m| m.role == crate::ai::AiRole::Tool);
            Ok(AiResponse {
                content: has_tool_result.then(|| "not json".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: (!has_tool_result).then(|| {
                    vec![crate::ai::ToolCall {
                        id: "call_1".to_string(),
                        function_name: "read".to_string(),
                        arguments: serde_json::json!({}),
                        thought_signature: None,
                    }]
                }),
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }
    }

    struct ToolThenJsonSession;

    #[async_trait]
    impl LlmSession for ToolThenJsonSession {
        type Output = Value;

        fn system_prompt(&self) -> String {
            "system".to_string()
        }

        fn initial_user_prompt(&self) -> String {
            "read, then answer in JSON".to_string()
        }

        async fn call_tool(&mut self, _name: &str, _args: Value) -> Result<Value> {
            Ok(serde_json::json!({ "ok": true }))
        }

        fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
            serde_json::from_str(response.content.as_deref().unwrap_or(""))
                .map_err(|e| ValidationError::FormatViolation(e.to_string()))
        }
    }

    #[tokio::test]
    async fn test_a_retry_still_replays_the_turns_that_were_accepted() {
        // Only the rejected answers are forgotten. The tool call turn before
        // them was fine, so the retry is served it from the cache and asks
        // the model again only for the answer.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));

        let mut per_attempt = Vec::new();
        for _attempt in 1..=2 {
            let before = calls.load(Ordering::SeqCst);
            let provider = CachingAiProvider::new(
                Arc::new(ToolThenRejected {
                    calls: calls.clone(),
                }),
                path.to_str().unwrap(),
                30,
            )
            .await
            .unwrap();
            let result = SessionRunner::new(&provider)
                .run(&mut ToolThenJsonSession)
                .await;
            assert!(result.is_err(), "every answer is rejected");
            per_attempt.push(calls.load(Ordering::SeqCst) - before);
        }

        // Attempt 1: the tool call turn, then three rejected answers.
        // Attempt 2: the tool call turn from the cache, then three answers.
        assert_eq!(per_attempt, vec![4, 3]);
    }

    /// Rejects the first answer of a conversation, accepts the answer given
    /// after the rejection, and counts how often it was actually asked.
    struct RejectedOnce {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for RejectedOnce {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let first_answer = request.messages.len() == 1;
            Ok(AiResponse {
                content: Some(if first_answer { "not json" } else { "{}" }.to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }
    }

    #[tokio::test]
    async fn test_a_stage_that_recovers_stays_cached() {
        // The first answer is rejected and the next one accepted, so the
        // stage succeeds. Nothing is forgotten, and a later run is served
        // the whole exchange from the cache.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));

        let mut per_run = Vec::new();
        for _run in 1..=2 {
            let before = calls.load(Ordering::SeqCst);
            let provider = CachingAiProvider::new(
                Arc::new(RejectedOnce {
                    calls: calls.clone(),
                }),
                path.to_str().unwrap(),
                30,
            )
            .await
            .unwrap();
            let result = SessionRunner::new(&provider).run(&mut JsonSession).await;
            assert!(result.is_ok(), "the second answer is accepted");
            per_run.push(calls.load(Ordering::SeqCst) - before);
        }

        assert_eq!(per_run, vec![2, 0], "calls per run");
    }

    /// Answers every request with a response the provider marked as cut off
    /// at the output limit, and counts how often it was actually asked.
    struct TruncatedAnswers {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for TruncatedAnswers {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AiResponse {
                content: Some("{\"conc".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: true,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }
    }

    #[tokio::test]
    async fn test_a_retry_after_a_truncated_answer_reaches_the_model() {
        // The runner gives up on a truncated answer before validating it.
        // The answer was still a successful API response, so it is cached,
        // and a retry must not be handed it again.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));

        let mut per_attempt = Vec::new();
        for _attempt in 1..=2 {
            let before = calls.load(Ordering::SeqCst);
            let provider = CachingAiProvider::new(
                Arc::new(TruncatedAnswers {
                    calls: calls.clone(),
                }),
                path.to_str().unwrap(),
                30,
            )
            .await
            .unwrap();
            let result = SessionRunner::new(&provider).run(&mut JsonSession).await;
            assert!(result.is_err(), "a truncated answer ends the session");
            per_attempt.push(calls.load(Ordering::SeqCst) - before);
        }

        assert_eq!(per_attempt, vec![1, 1], "calls per attempt");
    }

    /// Rejects the first answer of a conversation, then cuts the next one
    /// off, and counts how often it was actually asked.
    struct RejectedThenTruncated {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for RejectedThenTruncated {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let first_answer = request.messages.len() == 1;
            Ok(AiResponse {
                content: Some(if first_answer { "not json" } else { "{\"conc" }.to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: !first_answer,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }
    }

    #[tokio::test]
    async fn test_giving_up_on_a_truncated_answer_also_forgets_the_rejected_ones() {
        // A rejected answer, then a truncated one: the stage gives up, and a
        // retry must be asked both again rather than be served the rejection.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));

        let mut per_attempt = Vec::new();
        for _attempt in 1..=2 {
            let before = calls.load(Ordering::SeqCst);
            let provider = CachingAiProvider::new(
                Arc::new(RejectedThenTruncated {
                    calls: calls.clone(),
                }),
                path.to_str().unwrap(),
                30,
            )
            .await
            .unwrap();
            let result = SessionRunner::new(&provider).run(&mut JsonSession).await;
            assert!(
                result.is_err(),
                "the stage gives up on the truncated answer"
            );
            per_attempt.push(calls.load(Ordering::SeqCst) - before);
        }

        assert_eq!(per_attempt, vec![2, 2], "calls per attempt");
    }

    #[tokio::test]
    async fn test_a_retry_after_rejected_answers_reaches_the_model() {
        // local_review retries a failed patch review by building a fresh
        // cached provider over the same cache file and running again. The
        // first attempt fails because every answer is rejected. A retry is
        // there to ask the model again, so it must reach the model at least
        // once rather than be served the rejected answers from the cache.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));

        let mut per_attempt = Vec::new();
        for _attempt in 1..=2 {
            let before = calls.load(Ordering::SeqCst);
            let provider = CachingAiProvider::new(
                Arc::new(RejectedAnswers {
                    calls: calls.clone(),
                }),
                path.to_str().unwrap(),
                30,
            )
            .await
            .unwrap();
            let result = SessionRunner::new(&provider).run(&mut JsonSession).await;
            assert!(result.is_err(), "every answer is rejected");
            per_attempt.push(calls.load(Ordering::SeqCst) - before);
        }

        assert_eq!(
            per_attempt[0], 3,
            "attempt 1 asks until the validation limit"
        );
        assert!(
            per_attempt[1] > 0,
            "the retry never reached the model: calls per attempt {:?}",
            per_attempt
        );
    }

    /// Answers every request with JSON the session accepts, and counts how
    /// often it was actually asked.
    struct AcceptedAnswers {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for AcceptedAnswers {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AiResponse {
                content: Some("{}".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }
    }

    #[derive(Default)]
    struct PreparedIdentity {
        full: AtomicU64,
        cache: AtomicU64,
        calls: Arc<AtomicU64>,
        fail_cache: bool,
    }

    #[async_trait]
    impl AiProvider for PreparedIdentity {
        async fn prepare(&self) -> Result<()> {
            self.full.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn prepare_cache(&self) -> Result<()> {
            self.cache.fetch_add(1, Ordering::SeqCst);
            anyhow::ensure!(!self.fail_cache, "identity unavailable");
            Ok(())
        }

        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AiResponse {
                content: Some("{}".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 100_000,
            }
        }

        fn cache_identity(&self) -> String {
            if self.cache.load(Ordering::SeqCst) > 0 {
                "prepared".to_string()
            } else {
                "unprepared".to_string()
            }
        }
    }

    #[tokio::test]
    async fn missing_cache_identity_only_blocks_replay() {
        let inner = Arc::new(PreparedIdentity {
            fail_cache: true,
            ..Default::default()
        });
        let cache = CachingAiProvider::new(inner.clone(), ":memory:", 30)
            .await
            .unwrap();
        let req = AiRequest {
            conversation_id: Some(uuid::Uuid::new_v4()),
            ..Default::default()
        };
        let err = cache.generate_content(req.clone()).await.unwrap_err();
        assert_eq!(err.to_string(), "identity unavailable");
        assert_eq!(inner.calls.load(Ordering::SeqCst), 0);

        let cache = cache.record_only();
        cache.record_provenance(
            &req,
            AiResponseProvenance {
                answer_model: "stale".into(),
                usage_by_model: Vec::new(),
            },
        );
        cache.generate_content(req.clone()).await.unwrap();
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.response_model(&req), "mock");
        let mut rows = cache
            .store
            .conn
            .query("SELECT 1 FROM response_cache", ())
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cache_resolves_run_identity_before_first_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let inner = Arc::new(PreparedIdentity::default());
        let provider = CachingAiProvider::new(
            Arc::new(crate::workflow::WarmTurnGateProvider::new(inner.clone())),
            path.to_str().unwrap(),
            30,
        )
        .await
        .unwrap();
        provider
            .generate_content(AiRequest::default())
            .await
            .unwrap();
        provider
            .generate_content(AiRequest::default())
            .await
            .unwrap();
        assert_eq!(inner.full.load(Ordering::SeqCst), 0);
        assert_eq!(inner.cache.load(Ordering::SeqCst), 2);
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn replacing_the_provider_prepares_each_review_and_shares_cache_stats() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let cache = Arc::new(
            CachingAiProvider::new(
                Arc::new(RejectedAnswers {
                    calls: calls.clone(),
                }),
                dir.path().join("response_cache.db").to_str().unwrap(),
                30,
            )
            .await
            .unwrap(),
        );
        for _ in 0..2 {
            let inner = Arc::new(PreparedIdentity {
                calls: calls.clone(),
                ..Default::default()
            });
            let wrapped = inner.clone();
            let review = crate::ai::decorate_uncached(cache.clone(), move |_| wrapped);
            review.prepare().await.unwrap();
            assert_eq!(inner.full.load(Ordering::SeqCst), 1);
            review.generate_content(AiRequest::default()).await.unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let stats = cache.cache_stats().unwrap();
        assert_eq!(stats.hits_this_session + stats.hits_prev_session, 1);
    }

    #[tokio::test]
    async fn forget_resolves_run_identity_before_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));
        let new_provider = |inner: Arc<PreparedIdentity>| {
            let path = path.clone();
            async move {
                CachingAiProvider::new(inner, path.to_str().unwrap(), 30)
                    .await
                    .unwrap()
            }
        };
        let request = AiRequest::default();
        let fresh = || {
            Arc::new(PreparedIdentity {
                calls: calls.clone(),
                ..Default::default()
            })
        };
        new_provider(fresh())
            .await
            .generate_content(request.clone())
            .await
            .unwrap();
        let inner = fresh();
        let provider = new_provider(inner.clone()).await;
        provider.forget(&request).await;
        assert_eq!(inner.cache.load(Ordering::SeqCst), 1);
        assert_eq!(inner.full.load(Ordering::SeqCst), 0);
        provider.generate_content(request).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    struct FallbackAnswer {
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl AiProvider for FallbackAnswer {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AiResponse {
                content: Some("answer".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: Some(AiUsage {
                    prompt_tokens: 15,
                    completion_tokens: 5,
                    total_tokens: 20,
                    reasoning_tokens: Some(3),
                    cached_tokens: None,
                }),
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "primary".to_string(),
                context_window_size: 100_000,
            }
        }

        fn response_provenance(&self, _request: &AiRequest) -> Option<AiResponseProvenance> {
            Some(AiResponseProvenance {
                answer_model: "fallback".to_string(),
                usage_by_model: vec![
                    (
                        "primary".to_string(),
                        AiUsage {
                            prompt_tokens: 8,
                            completion_tokens: 2,
                            total_tokens: 10,
                            reasoning_tokens: Some(1),
                            cached_tokens: None,
                        },
                    ),
                    (
                        "fallback".to_string(),
                        AiUsage {
                            prompt_tokens: 7,
                            completion_tokens: 3,
                            total_tokens: 10,
                            reasoning_tokens: Some(2),
                            cached_tokens: None,
                        },
                    ),
                ],
            })
        }
    }

    #[tokio::test]
    async fn cached_fallback_preserves_answer_model_and_attempt_usage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));
        let new_provider = || {
            let calls = calls.clone();
            let path = path.clone();
            async move {
                CachingAiProvider::new(
                    Arc::new(FallbackAnswer { calls }),
                    path.to_str().unwrap(),
                    30,
                )
                .await
                .unwrap()
            }
        };
        let first = new_provider().await;
        let first_request = AiRequest {
            conversation_id: Some(uuid::Uuid::new_v4()),
            ..AiRequest::default()
        };
        first.generate_content(first_request.clone()).await.unwrap();
        assert_eq!(first.response_model(&first_request), "fallback");

        let replay = new_provider().await;
        let replay_request = AiRequest {
            conversation_id: Some(uuid::Uuid::new_v4()),
            ..AiRequest::default()
        };
        let response = replay
            .generate_content(replay_request.clone())
            .await
            .unwrap();
        assert_eq!(response.usage.unwrap().reasoning_tokens, Some(3));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(replay.response_model(&replay_request), "fallback");
        let provenance = replay.response_provenance(&replay_request).unwrap();
        assert_eq!(provenance.usage_by_model.len(), 2);
        assert_eq!(provenance.usage_by_model[0].0, "primary");
        assert_eq!(provenance.usage_by_model[0].1.total_tokens, 10);
        assert_eq!(provenance.usage_by_model[0].1.reasoning_tokens, Some(1));
        assert_eq!(provenance.usage_by_model[1].0, "fallback");
        assert_eq!(provenance.usage_by_model[1].1.total_tokens, 10);
        assert_eq!(provenance.usage_by_model[1].1.reasoning_tokens, Some(2));
    }

    #[tokio::test]
    async fn test_a_recording_run_asks_afresh_and_leaves_its_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let calls = Arc::new(AtomicU64::new(0));
        let provider = |record_only: bool| {
            let calls = calls.clone();
            let path = path.clone();
            async move {
                let cached = CachingAiProvider::new(
                    Arc::new(AcceptedAnswers { calls }),
                    path.to_str().unwrap(),
                    30,
                )
                .await
                .unwrap();
                if record_only {
                    cached.record_only()
                } else {
                    cached
                }
            }
        };

        // The second recording run asks again for the answer the first one
        // recorded.
        for _run in 1..=2 {
            SessionRunner::new(&provider(true).await)
                .run(&mut JsonSession)
                .await
                .unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        SessionRunner::new(&provider(false).await)
            .run(&mut JsonSession)
            .await
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a replaying run is served the recorded answer"
        );
    }

    #[tokio::test]
    async fn test_the_conversation_id_does_not_reach_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let provider = CachingAiProvider::new(
            Arc::new(RejectedAnswers {
                calls: Arc::new(AtomicU64::new(0)),
            }),
            path.to_str().unwrap(),
            30,
        )
        .await
        .unwrap();
        let key = |conversation_id: Option<uuid::Uuid>| {
            provider.compute_cache_key(&AiRequest {
                system: Some("Review this.".to_string()),
                conversation_id,
                ..Default::default()
            })
        };

        // The pre-ACP-SDK serializer sorted object keys. Pin the legacy
        // bytes independently of serde_json's active feature flags.
        let legacy = r#"{"messages":[],"system":"Review this."}"#;
        let eligible = key(Some(uuid::Uuid::new_v4()));
        assert_eq!(
            eligible,
            CachingAiProvider::compute_cache_key_for_identity(
                &provider.inner.cache_identity(),
                legacy,
                None,
            )
        );
        assert_eq!(key(Some(uuid::Uuid::new_v4())), eligible);
        assert_ne!(key(None), eligible);
    }

    #[tokio::test]
    async fn test_the_prompt_date_does_not_reach_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let provider = CachingAiProvider::new(
            Arc::new(RejectedAnswers {
                calls: Arc::new(AtomicU64::new(0)),
            }),
            path.to_str().unwrap(),
            30,
        )
        .await
        .unwrap();
        let key = |system: String| {
            provider.compute_cache_key(&AiRequest {
                system: Some(system),
                ..Default::default()
            })
        };

        // A week of dates, as the workflows format them.
        let keys: std::collections::HashSet<String> = (0..7)
            .map(|day| {
                let date =
                    chrono::NaiveDate::from_ymd_opt(2026, 10, 25).unwrap() + chrono::Days::new(day);
                key(format!(
                    "the current date is {}. Review this.",
                    date.format("%A, %B %d, %Y")
                ))
            })
            .collect();
        assert_eq!(keys.len(), 1);
        assert!(!keys.contains(&key(
            "the current date is Sunday, October 25, 2026. Review that.".to_string()
        )));

        // A date in the patch below it still counts.
        let patch = |date: &str| {
            key(format!(
                "the current date is Sunday, October 25, 2026.\n+ * {date}: fixed"
            ))
        };
        assert_ne!(
            patch("Monday, October 26, 2026"),
            patch("Tuesday, October 27, 2026")
        );
    }

    #[tokio::test]
    async fn cancelled_cache_work_keeps_its_slot_until_the_worker_exits() {
        static SLOTS: Semaphore = Semaphore::const_new(1);

        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(cache_work_with_slots(&SLOTS, move || {
            started.send(std::thread::current().id()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        assert_ne!(running.await.unwrap(), std::thread::current().id());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(SLOTS.available_permits(), 0);
        release.send(()).unwrap();
        let permit = tokio::time::timeout(Duration::from_secs(5), SLOTS.acquire())
            .await
            .expect("cache worker did not return its slot")
            .unwrap();
        drop(permit);
        assert_eq!(SLOTS.available_permits(), 1);
    }

    #[test]
    fn resume_reuses_the_original_before_other_efforts() {
        let mut request = AiRequest {
            system: Some("Monday, October 26, 2026".into()),
            conversation_id: Some(uuid::Uuid::new_v4()),
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..Default::default()
        };
        let primary = CachingAiProvider::canonical_request_json(&request);
        let actual = CachingAiProvider::candidate_canonicals(request.clone(), primary);
        let expected = [
            Some(ReasoningEffort::Medium),
            None,
            Some(ReasoningEffort::Low),
            Some(ReasoningEffort::High),
        ]
        .map(|effort| {
            request.reasoning_effort = effort;
            CachingAiProvider::canonical_request_json(&request)
        });
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn test_cross_model_replay_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("response_cache.db");
        let path_str = path.to_str().unwrap();

        struct MockModelProvider {
            model: String,
            identity: String,
            transport: Option<&'static str>,
            calls: Arc<AtomicU64>,
        }

        #[async_trait]
        impl AiProvider for MockModelProvider {
            async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(AiResponse {
                    content: Some(format!("answer from {}", self.model)),
                    thought: Some("internal reasoning".to_string()),
                    thought_signature: Some(format!("sig-{}", self.model)),
                    tool_calls: Some(vec![crate::ai::ToolCall {
                        id: "tc_1".to_string(),
                        function_name: "read".to_string(),
                        arguments: serde_json::json!({}),
                        thought_signature: Some(format!("tool-sig-{}", self.model)),
                    }]),
                    usage: Some(crate::ai::AiUsage {
                        prompt_tokens: 100,
                        completion_tokens: 20,
                        total_tokens: 120,
                        reasoning_tokens: None,
                        cached_tokens: None,
                    }),
                    truncated: false,
                })
            }

            fn get_capabilities(&self) -> ProviderCapabilities {
                ProviderCapabilities {
                    model_name: self.model.clone(),
                    context_window_size: 128_000,
                }
            }

            fn cache_identity(&self) -> String {
                self.identity.clone()
            }

            fn cache_transport(&self) -> Option<&'static str> {
                self.transport
            }
        }

        let calls1 = Arc::new(AtomicU64::new(0));
        let model1 = Arc::new(MockModelProvider {
            model: "model-a".to_string(),
            transport: None,
            identity: crate::ai::cache_identity_with("model-a", &[("thinking", Some("high"))]),
            calls: calls1.clone(),
        });

        let cached1 = CachingAiProvider::new(model1, path_str, 30).await.unwrap();
        let mut request_with_effort = AiRequest {
            messages: vec![crate::ai::AiMessage {
                role: crate::ai::AiRole::User,
                content: Some("test prompt".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..Default::default()
        };

        // First model generates and caches the answer with reasoning_effort = Some(Medium).
        let resp1 = cached1
            .generate_content(request_with_effort.clone())
            .await
            .unwrap();
        assert_eq!(resp1.content.as_deref(), Some("answer from model-a"));
        assert_eq!(calls1.load(Ordering::SeqCst), 1);

        // Same model cache hit preserves thought_signature on response and tool_calls.
        let resp1_cached = cached1
            .generate_content(request_with_effort.clone())
            .await
            .unwrap();
        assert_eq!(calls1.load(Ordering::SeqCst), 1);
        assert_eq!(
            resp1_cached.thought_signature.as_deref(),
            Some("sig-model-a")
        );
        assert_eq!(
            resp1_cached.tool_calls.as_ref().unwrap()[0]
                .thought_signature
                .as_deref(),
            Some("tool-sig-model-a")
        );

        // Second model with different model_name and knobs, without resume:
        // misses the cache because cache identities differ.
        let calls2 = Arc::new(AtomicU64::new(0));
        let model2 = Arc::new(MockModelProvider {
            model: "model-b".to_string(),
            transport: None,
            identity: crate::ai::cache_identity_with("model-b", &[("thinking", Some("medium"))]),
            calls: calls2.clone(),
        });
        let cached2_no_resume = CachingAiProvider::new(model2.clone(), path_str, 30)
            .await
            .unwrap();
        let resp2 = cached2_no_resume
            .generate_content(request_with_effort.clone())
            .await
            .unwrap();
        assert_eq!(resp2.content.as_deref(), Some("answer from model-b"));
        assert_eq!(calls2.load(Ordering::SeqCst), 1);

        // Third model with with_resume(true) and reasoning_effort = None (e.g. non-Argon model):
        // successfully replayed across models AND across different reasoning_effort values,
        // with foreign thought_signature stripped from response and tool_calls.
        request_with_effort.reasoning_effort = None;
        let request_no_effort = request_with_effort;
        let calls3 = Arc::new(AtomicU64::new(0));
        let model3 = Arc::new(MockModelProvider {
            model: "model-c".to_string(),
            transport: None,
            identity: crate::ai::cache_identity_with("model-c", &[("thinking", Some("high"))]),
            calls: calls3.clone(),
        });
        let cached3_resume = CachingAiProvider::new(model3.clone(), path_str, 30)
            .await
            .unwrap()
            .with_resume(true);
        let resp3 = cached3_resume
            .generate_content(request_no_effort.clone())
            .await
            .unwrap();
        // Model was never called because cached turn was replayed
        assert_eq!(calls3.load(Ordering::SeqCst), 0);
        assert!(resp3.content.is_some());
        assert!(resp3.thought_signature.is_none());
        assert!(
            resp3.tool_calls.as_ref().unwrap()[0]
                .thought_signature
                .is_none()
        );

        // Calling forget() with resume: true clears both primary and candidate hashes
        // across all reasoning_effort values and models.
        cached3_resume.forget(&request_no_effort).await;

        // Next generate_content() with model-c must now miss and call model-c.
        let resp4 = cached3_resume
            .generate_content(request_no_effort.clone())
            .await
            .unwrap();
        assert_eq!(resp4.content.as_deref(), Some("answer from model-c"));
        assert_eq!(calls3.load(Ordering::SeqCst), 1);

        // A configured knob can look exactly like a daemon identity.
        // Neither exact lookup nor cross-model resume may replay it.
        let legacy = Arc::new(MockModelProvider {
            model: "legacy".into(),
            transport: None,
            identity: crate::ai::cache_identity_with(
                "primary",
                &[("effort", Some("low|transport=daemon-v1"))],
            ),
            calls: Arc::new(AtomicU64::new(0)),
        });
        let unscoped = CachingAiProvider::new(legacy.clone(), path_str, 30)
            .await
            .unwrap();
        unscoped
            .generate_content(request_no_effort.clone())
            .await
            .unwrap();

        // A fallback can answer for the primary. Subsequent daemon runs
        // can still resume that response across models.
        let daemon_calls = Arc::new(AtomicU64::new(0));
        for name in ["model-c", "model-d"] {
            let provider = Arc::new(MockModelProvider {
                model: name.to_owned(),
                transport: Some("daemon-v1"),
                identity: crate::ai::cache_identity_with(
                    if name == "model-c" { "primary" } else { name },
                    &[("effort", Some("low")), ("transport", Some("daemon-v1"))],
                ),
                calls: daemon_calls.clone(),
            });
            let cached = CachingAiProvider::new(provider, path_str, 30)
                .await
                .unwrap()
                .with_resume(true);
            let reply = cached
                .generate_content(request_no_effort.clone())
                .await
                .unwrap();
            assert_eq!(daemon_calls.load(Ordering::SeqCst), 1);
            assert_eq!(reply.content.as_deref(), Some("answer from model-c"));
            if name == "model-d" {
                cached.forget(&request_no_effort).await;
            }
        }
        unscoped.generate_content(request_no_effort).await.unwrap();
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 1);
    }
}
