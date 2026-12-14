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

//! Turn-1 KV-cache warm-up gate for parallel workflow stages.
//!
//! When multiple parallel stages share an identical `(tools, system)` prefix
//! (for example, the 8 exploratory Linux review stages launched right after
//! `planning`), sending all 8 Turn-1 requests simultaneously creates a cold
//! thundering herd where every request pays full uncached prefill cost.
//!
//! [`WarmTurnGateProvider`] wraps the workflow's [`AiProvider`] so that for
//! each distinct `(tools, system)` prefix larger than [`DEFAULT_MIN_PREFIX_BYTES`],
//! the first Turn-1 request runs as the leader while concurrent Turn-1 siblings
//! wait (up to [`DEFAULT_WARM_WAIT_TIMEOUT`]) until the leader finishes Turn 1
//! and populates the provider's KV cache. Subsequent Turn-1 requests within
//! [`DEFAULT_WARM_TTL`] and all Turn-2+ requests proceed with zero delay.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::ai::{
    AiProvider, AiRequest, AiResponse, AiResponseProvenance, CacheStats, ProviderCapabilities,
};

/// Default maximum time waiting stages pause for the Turn-1 leader to populate
/// the provider's KV cache before proceeding on their own.
pub const DEFAULT_WARM_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Default duration during which a warmed prefix stays fresh without re-gating
/// subsequent stages (refreshed on every successful turn using that prefix).
pub const DEFAULT_WARM_TTL: Duration = Duration::from_secs(240);

/// Minimum system-prompt byte length required before Turn-1 warm-up gating
/// engages. Tiny prompts fall below provider implicit prefix cache thresholds.
pub const DEFAULT_MIN_PREFIX_BYTES: usize = 1024;

enum PrefixWarmState {
    Warming(Arc<watch::Sender<bool>>),
    Warm(Instant),
}

enum WarmTurnEntry {
    AlreadyWarm,
    Leader(WarmLeaderGuard),
    Wait(watch::Receiver<bool>),
}

struct WarmLeaderGuard {
    gate: Arc<WarmTurnGate>,
    key: [u8; 32],
    tx: Arc<watch::Sender<bool>>,
    warmed: bool,
}

impl WarmLeaderGuard {
    fn mark_warm(mut self) {
        self.warmed = true;
        {
            let mut map = self.gate.states.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(self.key, PrefixWarmState::Warm(Instant::now()));
        }
        let _ = self.tx.send(true);
    }
}

impl Drop for WarmLeaderGuard {
    fn drop(&mut self) {
        if !self.warmed {
            let mut map = self.gate.states.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(
                map.get(&self.key),
                Some(PrefixWarmState::Warming(existing)) if Arc::ptr_eq(existing, &self.tx)
            ) {
                map.remove(&self.key);
            }
            drop(map);
            let _ = self.tx.send(true);
        }
    }
}

/// Coordinates Turn-1 KV-cache warming across concurrent stages in a workflow.
pub struct WarmTurnGate {
    states: Mutex<HashMap<[u8; 32], PrefixWarmState>>,
    wait_timeout: Duration,
    warm_ttl: Duration,
    min_prefix_bytes: usize,
}

impl WarmTurnGate {
    pub fn new() -> Self {
        Self::with_config(
            DEFAULT_WARM_WAIT_TIMEOUT,
            DEFAULT_WARM_TTL,
            DEFAULT_MIN_PREFIX_BYTES,
        )
    }

    pub fn with_config(
        wait_timeout: Duration,
        warm_ttl: Duration,
        min_prefix_bytes: usize,
    ) -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            wait_timeout,
            warm_ttl,
            min_prefix_bytes,
        }
    }

    /// Computes a deterministic key over `(system, tools)` when the system
    /// prompt is large enough to benefit from prefix caching.
    pub fn compute_prefix_key(&self, request: &AiRequest) -> Option<[u8; 32]> {
        let system = request.system.as_deref()?;
        if system.len() < self.min_prefix_bytes {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"sys:");
        hasher.update(system.as_bytes());
        hasher.update(b"\0tools:");
        if let Some(tools) = &request.tools {
            let mut indices: Vec<usize> = (0..tools.len()).collect();
            indices.sort_by(|&a, &b| tools[a].name.cmp(&tools[b].name));
            for idx in indices {
                let tool = &tools[idx];
                hasher.update(tool.name.as_bytes());
                hasher.update(b"\0");
                hasher.update(tool.description.as_bytes());
                hasher.update(b"\0");
                if let Ok(params) = serde_json::to_vec(&tool.parameters) {
                    hasher.update(&params);
                }
                hasher.update(b"\0");
            }
        } else {
            hasher.update(b"<none>");
        }
        Some(hasher.finalize().into())
    }

    fn enter_turn1(self: &Arc<Self>, key: [u8; 32]) -> WarmTurnEntry {
        let mut map = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&key) {
            Some(PrefixWarmState::Warm(at)) if at.elapsed() < self.warm_ttl => {
                WarmTurnEntry::AlreadyWarm
            }
            Some(PrefixWarmState::Warming(tx)) => {
                // Subscribe to the stateful watch channel while holding the lock so
                // even if the leader finishes before the waiter's first poll, wait_for
                // observes `true` immediately without losing the wakeup.
                WarmTurnEntry::Wait(tx.subscribe())
            }
            _ => {
                let (tx, _rx) = watch::channel(false);
                let tx = Arc::new(tx);
                map.insert(key, PrefixWarmState::Warming(Arc::clone(&tx)));
                WarmTurnEntry::Leader(WarmLeaderGuard {
                    gate: Arc::clone(self),
                    key,
                    tx,
                    warmed: false,
                })
            }
        }
    }

    fn touch_warm(&self, key: [u8; 32]) {
        let mut map = self.states.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(map.get(&key), Some(PrefixWarmState::Warming(_))) {
            map.insert(key, PrefixWarmState::Warm(Instant::now()));
        }
    }
}

impl Default for WarmTurnGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Pass-through [`AiProvider`] decorator that applies a [`WarmTurnGate`] to
/// Turn-1 requests sharing an identical `(system, tools)` prefix.
pub struct WarmTurnGateProvider {
    inner: Arc<dyn AiProvider>,
    gate: Arc<WarmTurnGate>,
}

impl WarmTurnGateProvider {
    /// Keep a single gate inside the response cache, including when a
    /// provider already coordinates first turns across multiple patches.
    pub(crate) fn wrap_if_needed(provider: Arc<dyn AiProvider>) -> Arc<dyn AiProvider> {
        if provider.handles_warm_turn_gate() {
            provider
        } else {
            crate::ai::decorate_uncached(provider, |inner| Arc::new(Self::new(inner)))
        }
    }

    pub fn new(inner: Arc<dyn AiProvider>) -> Self {
        Self {
            inner,
            gate: Arc::new(WarmTurnGate::new()),
        }
    }

    pub fn with_gate(inner: Arc<dyn AiProvider>, gate: Arc<WarmTurnGate>) -> Self {
        Self { inner, gate }
    }
}

#[async_trait]
impl AiProvider for WarmTurnGateProvider {
    async fn prepare(&self) -> Result<()> {
        self.inner.prepare().await
    }

    async fn prepare_cache(&self) -> Result<()> {
        self.inner.prepare_cache().await
    }

    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        let key = self.gate.compute_prefix_key(&request);
        let is_turn_1 = request.messages.len() == 1;

        if is_turn_1 && let Some(k) = key {
            match self.gate.enter_turn1(k) {
                WarmTurnEntry::AlreadyWarm => {
                    let res = self.inner.generate_content(request).await;
                    if res.is_ok() {
                        self.gate.touch_warm(k);
                    }
                    return res;
                }
                WarmTurnEntry::Leader(guard) => {
                    let res = self.inner.generate_content(request).await;
                    if res.is_ok() {
                        guard.mark_warm();
                    }
                    return res;
                }
                WarmTurnEntry::Wait(mut rx) => {
                    if tokio::time::timeout(self.gate.wait_timeout, rx.wait_for(|&done| done))
                        .await
                        .is_err()
                    {
                        tracing::debug!(
                            "{}WarmTurnGate timed out after {:?}; proceeding with Turn 1",
                            request.context_tag.as_deref().unwrap_or(""),
                            self.gate.wait_timeout
                        );
                    }
                    let res = self.inner.generate_content(request).await;
                    if res.is_ok() {
                        self.gate.touch_warm(k);
                    }
                    return res;
                }
            }
        }

        let res = self.inner.generate_content(request).await;
        if res.is_ok()
            && let Some(k) = key
        {
            self.gate.touch_warm(k);
        }
        res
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
        self.inner.response_model(request)
    }

    fn response_provenance(&self, request: &AiRequest) -> Option<AiResponseProvenance> {
        self.inner.response_provenance(request)
    }

    fn cache_stats(&self) -> Option<CacheStats> {
        self.inner.cache_stats()
    }

    fn handles_active_budget(&self) -> bool {
        self.inner.handles_active_budget()
    }

    fn handles_dispatch_gate(&self) -> bool {
        self.inner.handles_dispatch_gate()
    }

    fn handles_request_telemetry(&self) -> bool {
        self.inner.handles_request_telemetry()
    }

    fn uses_agent_tools(&self) -> bool {
        self.inner.uses_agent_tools()
    }

    fn reports_agent_tool_usage(&self) -> bool {
        self.inner.reports_agent_tool_usage()
    }

    fn handles_warm_turn_gate(&self) -> bool {
        true
    }

    fn map_cached_inner(
        &self,
        decorator: &mut Option<crate::ai::AiProviderDecorator>,
    ) -> Option<Arc<dyn AiProvider>> {
        let rewrapped = self.inner.map_cached_inner(decorator)?;
        Some(Arc::new(Self {
            inner: rewrapped,
            gate: Arc::clone(&self.gate),
        }))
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
        self.inner.forget(request).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::logging_provider::LoggingProvider;
    use crate::ai::{AiMessage, AiRole, AiTool};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    fn make_request(system: &str, user_msg: &str, with_tools: bool, turn_2: bool) -> AiRequest {
        let mut messages = vec![AiMessage {
            role: AiRole::User,
            content: Some(user_msg.to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }];
        if turn_2 {
            messages.push(AiMessage {
                role: AiRole::Assistant,
                content: Some("ok".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            });
            messages.push(AiMessage {
                role: AiRole::User,
                content: Some("next".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            });
        }
        AiRequest {
            system: Some(system.to_string()),
            messages,
            tools: with_tools.then(|| {
                vec![AiTool {
                    name: "git_read_files".to_string(),
                    description: "Read files".to_string(),
                    parameters: json!({"type": "object"}),
                }]
            }),
            temperature: Some(1.0),
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        }
    }

    struct BlockingFirstProvider {
        in_flight: AtomicUsize,
        max_concurrent_during_first: AtomicUsize,
        call_num: AtomicUsize,
        first_started: Notify,
        release_first: Notify,
        fail_first: bool,
    }

    impl BlockingFirstProvider {
        fn new(fail_first: bool) -> Self {
            Self {
                in_flight: AtomicUsize::new(0),
                max_concurrent_during_first: AtomicUsize::new(0),
                call_num: AtomicUsize::new(0),
                first_started: Notify::new(),
                release_first: Notify::new(),
                fail_first,
            }
        }
    }

    #[async_trait]
    impl AiProvider for BlockingFirstProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            let idx = self.call_num.fetch_add(1, Ordering::SeqCst);
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_during_first
                .fetch_max(cur, Ordering::SeqCst);
            if idx == 0 {
                self.first_started.notify_one();
                self.release_first.notified().await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                if self.fail_first {
                    anyhow::bail!("simulated leader failure");
                }
            } else {
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(AiResponse {
                content: Some("ok".to_string()),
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
                context_window_size: 1000,
            }
        }
    }

    #[tokio::test]
    async fn test_warm_gate_serializes_cold_turn1_then_releases_siblings() {
        let inner = Arc::new(BlockingFirstProvider::new(false));
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_secs(5),
            Duration::from_secs(60),
            16,
        ));
        let provider = Arc::new(WarmTurnGateProvider::with_gate(inner.clone(), gate));
        let shared_sys = "shared system prompt prefix for warm gate test";

        let p1 = provider.clone();
        let h1 = tokio::spawn(async move {
            p1.generate_content(make_request(shared_sys, "stage 1", true, false))
                .await
        });
        inner.first_started.notified().await;

        let mut waiters = Vec::new();
        for i in 2..=5 {
            let p = provider.clone();
            waiters.push(tokio::spawn(async move {
                p.generate_content(make_request(shared_sys, &format!("stage {i}"), true, false))
                    .await
            }));
        }

        // Let waiter tasks reach the gate.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            inner.call_num.load(Ordering::SeqCst),
            1,
            "siblings must wait until leader completes Turn 1"
        );

        inner.release_first.notify_one();
        h1.await.unwrap().unwrap();
        for w in waiters {
            w.await.unwrap().unwrap();
        }
        assert_eq!(inner.call_num.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn test_warm_gate_releases_waiters_when_leader_fails() {
        let inner = Arc::new(BlockingFirstProvider::new(true));
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_secs(5),
            Duration::from_secs(60),
            16,
        ));
        let provider = Arc::new(WarmTurnGateProvider::with_gate(inner.clone(), gate));
        let shared_sys = "shared system prompt prefix for failure recovery";

        let p1 = provider.clone();
        let h1 = tokio::spawn(async move {
            p1.generate_content(make_request(shared_sys, "leader", true, false))
                .await
        });
        inner.first_started.notified().await;

        let p2 = provider.clone();
        let h2 = tokio::spawn(async move {
            p2.generate_content(make_request(shared_sys, "waiter", true, false))
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(inner.call_num.load(Ordering::SeqCst), 1);

        inner.release_first.notify_one();
        assert!(h1.await.unwrap().is_err());
        assert!(h2.await.unwrap().is_ok());
        assert_eq!(inner.call_num.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_warm_gate_times_out_safely_if_leader_stalls() {
        let inner = Arc::new(BlockingFirstProvider::new(false));
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_millis(40),
            Duration::from_secs(60),
            16,
        ));
        let provider = Arc::new(WarmTurnGateProvider::with_gate(inner.clone(), gate));
        let shared_sys = "shared system prompt prefix for timeout test";

        let p1 = provider.clone();
        let h1 = tokio::spawn(async move {
            p1.generate_content(make_request(shared_sys, "stalled leader", true, false))
                .await
        });
        inner.first_started.notified().await;

        // Waiter must proceed once wait_timeout expires even while leader is still running.
        provider
            .generate_content(make_request(shared_sys, "timed-out waiter", true, false))
            .await
            .unwrap();
        assert_eq!(inner.call_num.load(Ordering::SeqCst), 2);

        inner.release_first.notify_one();
        h1.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_warm_gate_does_not_block_turn2_or_distinct_prefixes() {
        let inner = Arc::new(BlockingFirstProvider::new(false));
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_secs(5),
            Duration::from_secs(60),
            16,
        ));
        let provider = Arc::new(WarmTurnGateProvider::with_gate(inner.clone(), gate));
        let shared_sys = "shared system prompt prefix for bypass test";

        let p1 = provider.clone();
        let h1 = tokio::spawn(async move {
            p1.generate_content(make_request(shared_sys, "leader", true, false))
                .await
        });
        inner.first_started.notified().await;

        // Turn 2+ with same prefix bypasses the gate immediately.
        provider
            .generate_content(make_request(shared_sys, "turn2", true, true))
            .await
            .unwrap();
        // Turn 1 with different tools (None vs Some) has a different prefix key and bypasses.
        provider
            .generate_content(make_request(shared_sys, "no-tools", false, false))
            .await
            .unwrap();
        assert_eq!(inner.call_num.load(Ordering::SeqCst), 3);

        inner.release_first.notify_one();
        h1.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_warm_gate_has_no_lost_wakeup_when_leader_finishes_before_waiter_polls() {
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_secs(5),
            Duration::from_secs(60),
            16,
        ));
        let key = gate
            .compute_prefix_key(&make_request(
                "shared system prompt prefix for lost-wakeup test",
                "turn 1",
                true,
                false,
            ))
            .unwrap();

        // Leader enters, then waiter enters while leader is warming.
        let leader = match gate.enter_turn1(key) {
            WarmTurnEntry::Leader(g) => g,
            _ => panic!("expected Leader"),
        };
        let mut rx_warm = match gate.enter_turn1(key) {
            WarmTurnEntry::Wait(rx) => rx,
            _ => panic!("expected Wait"),
        };
        // Leader finishes and marks warm BEFORE rx_warm is ever polled.
        leader.mark_warm();
        tokio::time::timeout(Duration::from_millis(50), rx_warm.wait_for(|&done| done))
            .await
            .expect("waiter must not stall when leader marks warm before first poll")
            .unwrap();

        // Repeat for leader drop (error/cancel) before waiter polls.
        let key2 = gate
            .compute_prefix_key(&make_request(
                "distinct system prompt prefix for leader-drop lost-wakeup test",
                "turn 1",
                true,
                false,
            ))
            .unwrap();
        let leader2 = match gate.enter_turn1(key2) {
            WarmTurnEntry::Leader(g) => g,
            _ => panic!("expected Leader"),
        };
        let mut rx_drop = match gate.enter_turn1(key2) {
            WarmTurnEntry::Wait(rx) => rx,
            _ => panic!("expected Wait"),
        };
        drop(leader2);
        tokio::time::timeout(Duration::from_millis(50), rx_drop.wait_for(|&done| done))
            .await
            .expect("waiter must not stall when leader drops before first poll")
            .unwrap();
    }

    #[tokio::test]
    async fn test_warm_gate_decorates_inside_cache_through_logging_provider() {
        use std::sync::atomic::AtomicBool;

        struct FakeCacheProvider {
            inner: Arc<dyn AiProvider>,
            hit_seen: Arc<AtomicBool>,
        }

        #[async_trait]
        impl AiProvider for FakeCacheProvider {
            async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
                if request.messages.first().and_then(|m| m.content.as_deref()) == Some("cached") {
                    self.hit_seen.store(true, Ordering::SeqCst);
                    return Ok(AiResponse {
                        content: Some("from-cache".to_string()),
                        thought: None,
                        thought_signature: None,
                        tool_calls: None,
                        usage: None,
                        truncated: false,
                    });
                }
                self.inner.generate_content(request).await
            }

            fn get_capabilities(&self) -> ProviderCapabilities {
                self.inner.get_capabilities()
            }

            fn map_cached_inner(
                &self,
                decorator: &mut Option<crate::ai::AiProviderDecorator>,
            ) -> Option<Arc<dyn AiProvider>> {
                let f = decorator.take()?;
                Some(Arc::new(Self {
                    inner: f(Arc::clone(&self.inner)),
                    hit_seen: Arc::clone(&self.hit_seen),
                }))
            }
        }

        let inner = Arc::new(BlockingFirstProvider::new(false));
        let hit_seen = Arc::new(AtomicBool::new(false));
        let cached: Arc<dyn AiProvider> = Arc::new(FakeCacheProvider {
            inner: inner.clone(),
            hit_seen: hit_seen.clone(),
        });
        let logged: Arc<dyn AiProvider> = Arc::new(LoggingProvider::new(cached));
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_secs(5),
            Duration::from_secs(60),
            16,
        ));
        let decorated = crate::ai::decorate_uncached(logged, move |p| {
            Arc::new(WarmTurnGateProvider::with_gate(p, Arc::clone(&gate)))
        });

        let shared_sys = "shared system prompt prefix for cache layering test";
        // Start an uncached leader that blocks inside the remote provider.
        let p1 = decorated.clone();
        let h1 = tokio::spawn(async move {
            p1.generate_content(make_request(shared_sys, "uncached", true, false))
                .await
        });
        inner.first_started.notified().await;

        // A cached sibling must return immediately from the outer cache without
        // blocking behind the in-flight uncached leader in WarmTurnGate.
        let cached_resp = tokio::time::timeout(
            Duration::from_millis(200),
            decorated.generate_content(make_request(shared_sys, "cached", true, false)),
        )
        .await
        .expect("cached sibling must bypass inner WarmTurnGate")
        .unwrap();
        assert_eq!(cached_resp.content.as_deref(), Some("from-cache"));
        assert!(hit_seen.load(Ordering::SeqCst));
        assert_eq!(inner.call_num.load(Ordering::SeqCst), 1);

        inner.release_first.notify_one();
        h1.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn test_warm_gate_already_warm_ttl_expiry_touch_warm_and_short_prompt() {
        let gate = Arc::new(WarmTurnGate::with_config(
            Duration::from_secs(5),
            Duration::from_secs(10),
            16,
        ));

        // None or short system prompts bypass gating cleanly.
        let mut no_sys = make_request("ignored", "turn 1", true, false);
        no_sys.system = None;
        assert!(gate.compute_prefix_key(&no_sys).is_none());
        assert!(
            gate.compute_prefix_key(&make_request("short", "turn 1", true, false))
                .is_none()
        );

        let key = gate
            .compute_prefix_key(&make_request(
                "shared system prompt prefix for ttl test",
                "turn 1",
                true,
                false,
            ))
            .unwrap();

        // Cold prefix elects a Leader; concurrent touch_warm() must NOT overwrite Warming.
        let leader = match gate.enter_turn1(key) {
            WarmTurnEntry::Leader(g) => g,
            _ => panic!("expected Leader"),
        };
        gate.touch_warm(key);
        assert!(
            matches!(gate.enter_turn1(key), WarmTurnEntry::Wait(_)),
            "touch_warm must preserve an active Warming entry"
        );
        leader.mark_warm();

        // Immediately after mark_warm(), Turn-1 enters AlreadyWarm fast path.
        assert!(matches!(gate.enter_turn1(key), WarmTurnEntry::AlreadyWarm));

        // touch_warm() refreshes warm_ttl so the prefix stays warm across partial intervals.
        tokio::time::advance(Duration::from_secs(6)).await;
        gate.touch_warm(key);
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(
            matches!(gate.enter_turn1(key), WarmTurnEntry::AlreadyWarm),
            "touch_warm should refresh warm_ttl"
        );

        // Advancing past warm_ttl expires the warm state and re-elects a Leader.
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(
            matches!(gate.enter_turn1(key), WarmTurnEntry::Leader(_)),
            "expired warm_ttl must re-elect a Leader"
        );

        // Verify handles_warm_turn_gate() across stdio IPC clients and decorators.
        let stdio_gem: Arc<dyn AiProvider> = Arc::new(crate::ai::gemini::StdioGeminiClient::new());
        let stdio_claude: Arc<dyn AiProvider> =
            Arc::new(crate::ai::claude::StdioClaudeClient::new());
        assert!(stdio_gem.handles_warm_turn_gate());
        assert!(stdio_claude.handles_warm_turn_gate());
        let logged_stdio: Arc<dyn AiProvider> = Arc::new(LoggingProvider::new(stdio_gem));
        assert!(logged_stdio.handles_warm_turn_gate());

        let inner = Arc::new(BlockingFirstProvider::new(false));
        assert!(!inner.handles_warm_turn_gate());
        let wrapped = WarmTurnGateProvider::wrap_if_needed(inner);
        assert!(wrapped.handles_warm_turn_gate());
        let logged_wrapped: Arc<dyn AiProvider> = Arc::new(LoggingProvider::new(wrapped));
        assert!(logged_wrapped.handles_warm_turn_gate());
        assert!(Arc::ptr_eq(
            &logged_wrapped,
            &WarmTurnGateProvider::wrap_if_needed(logged_wrapped.clone())
        ));
    }
}
