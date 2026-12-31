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

//! Pace cache-cold Codex turns only after observing a shared input prefix.
//!
//! This gate is shared across a local review run. The workflow warm gate is
//! scoped to a patch; without a provider gate, many patches can submit the
//! same cold prefix at once. The hash only coordinates requests and is never
//! used as a response-cache key.

use std::cell::RefCell;
use std::collections::{HashMap, hash_map::RandomState};
use std::hash::BuildHasher;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::Instant;

use super::CodexRoute;
use crate::ai::backoff_provider::{QuotaWaitGuard, RetryBudget};
use crate::ai::session::SYSTEM_PREFIX;
use crate::ai::wait_trace::Wait;
use crate::ai::{
    AiProvider, AiRequest, AiResponse, AiResponseProvenance, CacheStats, ProviderCapabilities,
};

tokio::task_local! {
    static CURRENT_ADMISSION: (CodexRoute, RefCell<Admission>);
}

pub(super) fn current_admission(route: &CodexRoute) -> (Duration, Option<u64>) {
    CURRENT_ADMISSION
        .try_with(|(admitted, slot)| {
            let mut admission = slot.borrow_mut();
            // The catalog may have recovered while we queued for a permit.
            // Wake followers now, before starting an unrelated model turn.
            if prefix_route(admitted) != prefix_route(route) {
                admission.invalidate();
            }
            (admission.waited, admission.group)
        })
        .unwrap_or_default()
}

pub(super) fn finish_primary(route: &CodexRoute, warmed: bool) {
    // A fallback may take another full turn or be cancelled. Neither
    // should delay or undo publication of the primary's outcome.
    let _ = CURRENT_ADMISSION.try_with(|(admitted, slot)| {
        let mut admission = slot.borrow_mut();
        // A route change in the queue means the turn ran in isolation.
        let same_route = prefix_route(admitted) == prefix_route(route);
        admission.finish(warmed && same_route);
    });
}

/// Admission sits before the concurrency limiter so siblings waiting on a
/// common cold prefix do not consume model slots or dispatch pacing.
pub(super) struct ColdPrefixGateProvider {
    inner: Arc<dyn AiProvider>,
    gate: Arc<WarmGate>,
    routes: Arc<Mutex<Vec<CodexRoute>>>,
    budget: Option<Arc<dyn RetryBudget>>,
}

impl ColdPrefixGateProvider {
    async fn prepared_route(&self) -> Result<CodexRoute> {
        self.inner.prepare().await?;
        Ok(super::lock_unpoisoned(&self.routes)[0].clone())
    }

    pub(super) fn new(
        inner: Arc<dyn AiProvider>,
        gate: Arc<WarmGate>,
        routes: Arc<Mutex<Vec<CodexRoute>>>,
        budget: Option<Arc<dyn RetryBudget>>,
    ) -> Self {
        Self {
            inner,
            gate,
            routes,
            budget,
        }
    }
}

#[async_trait]
impl AiProvider for ColdPrefixGateProvider {
    async fn prepare(&self) -> Result<()> {
        self.inner.prepare().await
    }

    async fn prepare_cache(&self) -> Result<()> {
        self.inner.prepare_cache().await
    }

    async fn generate_content(&self, mut request: AiRequest) -> Result<AiResponse> {
        // Backoff prepares only once. A failed catalog lookup may be
        // retried after its cooldown, changing the route used for this turn.
        let mut route = self.prepared_route().await?;
        let _wait = self.budget.as_ref().map(|budget| {
            budget.on_wait_start();
            QuotaWaitGuard(budget.as_ref())
        });
        let admission = self
            .gate
            .enter_with_refresh(&mut route, &mut request, || self.prepared_route())
            .await?;
        drop(_wait);
        // Dropping the scope before the primary completes drops its leader
        // guard and permits exactly one waiting sibling to try again.
        CURRENT_ADMISSION
            .scope(
                (route, RefCell::new(admission)),
                self.inner.generate_content(request),
            )
            .await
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

    fn handles_warm_turn_gate(&self) -> bool {
        true
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        self.inner.get_capabilities()
    }

    fn cache_stats(&self) -> Option<CacheStats> {
        self.inner.cache_stats()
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

    async fn forget(&self, request: &AiRequest) {
        self.inner.forget(request).await;
    }
}

// A Codex turn may remain active for the 15-minute idle timeout. Give its
// leader time to finish before releasing a burst of otherwise cold siblings.
const MAX_WAIT: Duration = Duration::from_secs(16 * 60);
const WARM_TTL: Duration = Duration::from_secs(240);
// Only a hint for deciding whether to fork. A burst of distinct prompts
// should neither grow this table indefinitely nor displace live leaders.
const MAX_SEEN_PREFIXES: usize = 8192;

type Key = [u8; 32];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PrefixKeys {
    shared: Key,
    system: Key,
}

enum State {
    Warming(Arc<watch::Sender<bool>>, u64),
    Warm(Instant),
}

struct Seen {
    stage: uuid::Uuid,
    at: Instant,
    // A switch always promotes the previous stage to most recent
    // other user. Retries refresh only the current stage.
    other_at: Option<Instant>,
}

#[derive(Default)]
struct PrefixStates {
    seen: HashMap<Key, Seen>,
    entries: HashMap<Key, State>,
    next_expiry: Option<Instant>,
}

impl PrefixStates {
    fn prune(&mut self, now: Instant) {
        // Insertions and refreshes can only expire later. Avoid scanning
        // all the prefixes on every admission of a large review.
        let next = self.next_expiry.get_or_insert(now + WARM_TTL);
        if now < *next {
            return;
        }
        *next = now + WARM_TTL;
        self.seen.retain(|_, seen| {
            let expires = seen.at + WARM_TTL;
            if expires <= now {
                return false;
            }
            *next = (*next).min(expires);
            true
        });
        self.entries.retain(|_, state| {
            let State::Warm(at) = state else {
                return true;
            };
            let expires = *at + WARM_TTL;
            if expires <= now {
                return false;
            }
            *next = (*next).min(expires);
            true
        });
    }
}

#[derive(Default)]
pub(super) struct WarmGate {
    states: Mutex<PrefixStates>,
    groups: RandomState,
}

#[derive(Default)]
pub(super) struct Admission {
    waited: Duration,
    group: Option<u64>,
    prefix: Option<(Arc<WarmGate>, PrefixKeys)>,
    leader: Option<Arc<watch::Sender<bool>>>,
}

impl Admission {
    fn invalidate(&mut self) {
        self.finish(false);
        self.group = None;
    }

    fn finish(&mut self, warmed: bool) {
        if let Some((gate, keys)) = self.prefix.take() {
            gate.finish(keys, self.leader.take(), warmed);
        }
    }
}

impl WarmGate {
    fn finish(&self, keys: PrefixKeys, leader: Option<Arc<watch::Sender<bool>>>, warmed: bool) {
        if !warmed && leader.is_none() {
            return;
        }
        let mut cache = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let states = &mut cache.entries;
        let now = Instant::now();
        // A primary turn uses both prefixes even if it only led the tail
        // or was admitted warm. Publish both before waking any waiters,
        // leaving reservations taken by other turns intact.
        for key in [keys.shared, keys.system] {
            match states.get_mut(&key) {
                Some(State::Warming(signal, _))
                    if leader.as_ref().is_some_and(|own| Arc::ptr_eq(own, signal)) =>
                {
                    if warmed {
                        states.insert(key, State::Warm(now));
                    } else {
                        states.remove(&key);
                    }
                }
                Some(State::Warm(at)) if warmed => *at = now,
                None if warmed => {
                    // An expired key may have been pruned during the turn.
                    states.insert(key, State::Warm(now));
                }
                _ => {}
            }
        }
        drop(cache);
        if let Some(signal) = leader {
            signal.send_replace(true);
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if self.leader.is_some() {
            self.finish(false);
        }
    }
}

impl WarmGate {
    fn repeated(&self, key: Key, stage: uuid::Uuid) -> bool {
        let mut cache = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        cache.prune(now);
        if cache.seen.len() >= MAX_SEEN_PREFIXES && !cache.seen.contains_key(&key) {
            return false;
        }
        let seen = cache.seen.entry(key).or_insert(Seen {
            stage,
            at: now,
            other_at: None,
        });
        if seen.stage != stage {
            seen.other_at = Some(seen.at);
            seen.stage = stage;
        }
        seen.at = now;
        seen.other_at.is_some_and(|at| now < at + WARM_TTL)
    }

    async fn eligible(
        &self,
        route: &CodexRoute,
        request: &mut AiRequest,
    ) -> Result<Option<PrefixKeys>> {
        let Some(stage) = request.conversation_id else {
            return Ok(None);
        };
        // Blocking workers don't inherit the session's task-local hint.
        let end = SYSTEM_PREFIX.try_with(|end| *end).unwrap_or_default();
        let keys = if request.messages.len() == 1
            && (request
                .tools
                .as_ref()
                .is_some_and(|tools| !tools.is_empty())
                || request
                    .system
                    .as_ref()
                    .is_some_and(|s| s.len() >= 64 * 1024))
        {
            // Even without system text, serializing tool schemas can be
            // expensive. Move the request rather than sizing them twice.
            let owned = std::mem::take(request);
            let route = route.clone();
            let (keys, owned) =
                tokio::task::spawn_blocking(move || (prefix_keys(&route, &owned, end), owned))
                    .await?;
            *request = owned;
            keys
        } else {
            prefix_keys(route, request, end)
        };
        let Some(keys) = keys else { return Ok(None) };
        // The first stage starts immediately. Only an observed match
        // justifies paying for a fork; never wait for a possible peer.
        Ok(self.repeated(keys.system, stage).then_some(keys))
    }

    #[cfg(test)]
    pub(in crate::ai::codex_cli) fn prime(&self, route: &CodexRoute, request: &AiRequest) {
        self.repeated(
            prefix_keys(route, request, None).unwrap().system,
            uuid::Uuid::new_v4(),
        );
    }

    async fn enter_with_refresh<F: Future<Output = Result<CodexRoute>>>(
        self: &Arc<Self>,
        route: &mut CodexRoute,
        request: &mut AiRequest,
        refresh: impl Fn() -> F,
    ) -> Result<Admission> {
        let Some(mut keys) = self.eligible(route, request).await? else {
            return Ok(Admission::default());
        };
        let started = Instant::now();
        let mut admission = Admission::default();
        loop {
            let was_leader = admission.leader.is_some();
            let wait = self.reserve(keys, &mut admission);
            if !was_leader && admission.leader.is_some() {
                tracing::debug!(target: "sashiko::ai::wait", "codex_warm_leader {}", serde_json::json!({
                    "conversation": request.conversation_id,
                    "warm_group": admission.group.map(|id| format!("{id:016x}")),
                }));
            }
            let Some((mut receiver, group)) = wait else {
                return Ok(admission);
            };
            let remaining = MAX_WAIT.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                tracing::debug!("codex-cli: cold-prefix wait timed out");
                return Ok(admission);
            }
            let wait_started = Instant::now();
            let mut trace = Wait::new("cold_prefix", request.conversation_id);
            trace.warm_group = Some(group);
            let _ = trace
                .run(tokio::time::timeout(
                    remaining,
                    receiver.wait_for(|&done| done),
                ))
                .await;
            admission.waited += wait_started.elapsed();

            // A failed catalog lookup may recover while waiting. Release
            // the old reservation before looking up the new route, but
            // keep one deadline across re-elections and route changes.
            let prepared = refresh().await?;
            if prefix_route(route) != prefix_route(&prepared) {
                admission.invalidate();
                *route = prepared;
                let Some(updated) = self.eligible(route, request).await? else {
                    return Ok(admission);
                };
                keys = updated;
            }
        }
    }

    fn reserve(
        self: &Arc<Self>,
        keys: PrefixKeys,
        admission: &mut Admission,
    ) -> Option<(watch::Receiver<bool>, u64)> {
        let mut cache = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        cache.prune(Instant::now());
        let states = &mut cache.entries;
        let group = self.groups.hash_one(keys.system);

        // Elect one leader per full prompt first. Its siblings wait only
        // for it, not for every other leader sharing the instructions.
        // The admission owns the reservation even while awaiting a guide.
        let signal = if let Some(signal) = &admission.leader {
            signal
        } else {
            admission.group = Some(group);
            admission.prefix = Some((Arc::clone(self), keys));
            match states.get(&keys.system) {
                Some(State::Warm(_)) => return None,
                Some(State::Warming(signal, id)) => return Some((signal.subscribe(), *id)),
                None => {
                    let signal = Arc::new(watch::Sender::new(false));
                    states.insert(keys.system, State::Warming(Arc::clone(&signal), group));
                    admission.leader.insert(signal)
                }
            }
        };
        if keys.shared == keys.system {
            return None;
        }
        match states.get(&keys.shared) {
            Some(State::Warm(_)) => None,
            Some(State::Warming(signal, id)) => Some((signal.subscribe(), *id)),
            None => {
                states.insert(keys.shared, State::Warming(Arc::clone(signal), group));
                None
            }
        }
    }
}

fn prefix_route(route: &CodexRoute) -> (&str, Option<&str>, super::CyberTier, bool) {
    (
        &route.model,
        route.effort.as_deref(),
        route.cyber_tier,
        route.pass_cyber_tier,
    )
}

fn prefix_keys(route: &CodexRoute, request: &AiRequest, end: Option<usize>) -> Option<PrefixKeys> {
    if request.messages.len() != 1 || request.messages[0].role != crate::ai::AiRole::User {
        return None;
    }
    let system = request.system.as_deref().unwrap_or_default();
    let tools = request.tools.as_deref().unwrap_or_default();
    if system.is_empty() && tools.is_empty() {
        return None;
    }
    // Codex registers stage tools in their supplied order before system
    // text. Even an explicitly empty system prompt adds framing.
    let route_and_tools =
        serde_json::to_vec(&(prefix_route(route), tools, request.system.is_some())).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(b"codex-cold-prefix-v1\0");
    hasher.update((route_and_tools.len() as u64).to_le_bytes());
    hasher.update(route_and_tools);
    let end = end
        .filter(|&n| n > 0 && system.is_char_boundary(n))
        .unwrap_or(system.len());
    let (prefix, tail) = system.split_at(end);
    hasher.update(prefix);
    // Keep instruction keys separate from full prompts, even if one
    // template ends exactly where another puts its patch context.
    let shared = (!tail.is_empty()).then(|| hasher.clone().chain_update([0]).finalize().into());
    hasher.update(tail);
    let system = hasher.chain_update([1]).finalize().into();
    let shared = shared.unwrap_or(system);
    Some(PrefixKeys { shared, system })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{AiMessage, AiRole, AiTool};
    use std::future::Future;
    use std::task::Context;
    use tokio::sync::{Notify, Semaphore};

    const GUIDES: &str = "Review instructions\n\n# shared.md\nShared guidance.\n";

    fn with_guides<T>(future: impl Future<Output = T>) -> impl Future<Output = T> {
        SYSTEM_PREFIX.scope(Some(GUIDES.len()), future)
    }

    impl WarmGate {
        async fn enter(self: &Arc<Self>, route: &CodexRoute, request: &AiRequest) -> Admission {
            self.prime(route, request);
            with_guides(
                self.enter_with_refresh(&mut route.clone(), &mut request.clone(), || {
                    std::future::ready(Ok(route.clone()))
                }),
            )
            .await
            .unwrap()
        }
    }

    #[test]
    fn warm_prefixes_survive_large_review() {
        let gate = Arc::new(WarmGate::default());
        let mut first = [0; 32];
        first[..8].copy_from_slice(&2_u64.to_le_bytes());
        for stage in 1..=4097_u64 {
            let mut system = [0; 32];
            system[..8].copy_from_slice(&(stage + 1).to_le_bytes());
            let keys = PrefixKeys {
                shared: [0; 32],
                system,
            };
            let mut admission = Admission::default();
            assert!(gate.reserve(keys, &mut admission).is_none());
            admission.finish(true);
        }
        assert!(matches!(
            gate.states.lock().unwrap().entries.get(&first),
            Some(State::Warm(..))
        ));
    }

    fn request(tail: &str) -> AiRequest {
        AiRequest {
            system: Some(format!("{GUIDES}{tail}")),
            conversation_id: Some(uuid::Uuid::new_v4()),
            messages: vec![AiMessage {
                role: AiRole::User,
                content: Some("review".into()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }],
            ..Default::default()
        }
    }

    fn inspect_tool() -> AiTool {
        AiTool {
            name: "inspect".into(),
            description: "Read source".into(),
            parameters: serde_json::json!({"type":"object"}),
        }
    }

    #[test]
    fn groups_shared_prefix_but_not_different_routes_or_followups() {
        let route = super::super::tests::route(Some("medium"));
        let first = request("one");
        let second = request("two");
        let end = Some(GUIDES.len());
        let keys = prefix_keys(&route, &first, end).unwrap();
        let other_tail = prefix_keys(&route, &second, end).unwrap();
        assert_eq!(keys.shared, other_tail.shared);
        assert_ne!(keys.system, other_tail.system);
        let separate = |route: &CodexRoute, request: &AiRequest| {
            let other = prefix_keys(route, request, end).unwrap();
            assert_ne!(keys.shared, other.shared);
            assert_ne!(keys.system, other.system);
        };

        let mut other = route.clone();
        other.effort = Some("high".into());
        separate(&other, &first);
        other = route.clone();
        other.model = "fallback".into();
        separate(&other, &first);
        other = route.clone();
        other.cyber_tier = super::super::CyberTier::DaybreakBlue;
        separate(&other, &first);

        let mut with_tool = first.clone();
        with_tool.tools = Some(vec![inspect_tool()]);
        separate(&route, &with_tool);

        let mut followup = first.clone();
        followup.messages[0].role = AiRole::Assistant;
        assert!(prefix_keys(&route, &followup, end).is_none());
        followup.messages[0].role = AiRole::User;
        followup.messages.push(followup.messages[0].clone());
        assert!(prefix_keys(&route, &followup, end).is_none());
    }

    #[test]
    fn guide_differences_past_the_initial_boilerplate_separate_groups() {
        let route = super::super::tests::route(None);
        let common = "Same opening paragraph.\n".repeat(512);
        let keys = |guide: &str| {
            let mut req = request("patch");
            let instructions = format!("{common}{guide}");
            req.system = Some(format!("{instructions}\nPatch context"));
            prefix_keys(&route, &req, Some(instructions.len())).unwrap()
        };
        assert_ne!(keys("guide A").shared, keys("guide B").shared);
    }

    #[test]
    fn missing_or_invalid_boundaries_use_the_full_key_even_for_tools_alone() {
        let route = super::super::tests::route(None);
        let mut req = request("");
        req.system = Some("é".repeat(5000));
        for end in [None, Some(0), Some(1), Some(usize::MAX)] {
            let keys = prefix_keys(&route, &req, end).unwrap();
            assert_eq!(keys.shared, keys.system);
        }
        req.system = None;
        assert!(prefix_keys(&route, &req, None).is_none());
        req.tools = Some(vec![inspect_tool()]);
        let tools_only = prefix_keys(&route, &req, None).unwrap();
        assert_eq!(tools_only.shared, tools_only.system);
        req.system = Some(String::new());
        assert_ne!(prefix_keys(&route, &req, None).unwrap(), tools_only);
        req.tools = Some(vec![]);
        assert!(prefix_keys(&route, &req, None).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn full_hint_table_keeps_matches_and_isolates_new_prompts_until_expiry() {
        let gate = WarmGate::default();
        let stage = uuid::Uuid::new_v4();
        for i in 0..MAX_SEEN_PREFIXES {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            assert!(!gate.repeated(key, stage));
        }
        assert!(gate.repeated([0; 32], uuid::Uuid::new_v4()));
        let route = super::super::tests::route(None);
        for _ in 0..2 {
            assert!(
                gate.eligible(&route, &mut request("new"))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(gate.states.lock().unwrap().seen.len(), MAX_SEEN_PREFIXES);
        tokio::time::advance(WARM_TTL).await;
        assert!(
            gate.eligible(&route, &mut request("new"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            gate.eligible(&route, &mut request("new"))
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(gate.states.lock().unwrap().seen.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn only_repeated_tracked_prompts_share() {
        let gate = WarmGate::default();
        let route = super::super::tests::route(None);
        let mut req = request("a");
        let stage = req.conversation_id.take();
        assert!(gate.eligible(&route, &mut req).await.unwrap().is_none());
        req.conversation_id = stage;
        for _ in 0..2 {
            assert!(gate.eligible(&route, &mut req).await.unwrap().is_none());
        }
        let mut short = request("");
        short.system = Some("s".into());
        for mut other in [request("b"), short] {
            assert!(gate.eligible(&route, &mut other).await.unwrap().is_none());
        }
        let mut second = request("a");
        assert!(gate.eligible(&route, &mut second).await.unwrap().is_some());
        tokio::time::advance(WARM_TTL).await;
        assert!(gate.eligible(&route, &mut req).await.unwrap().is_none());
        assert_eq!(gate.states.lock().unwrap().seen.len(), 1);
    }

    #[tokio::test]
    async fn first_stage_never_waits_for_a_possible_match() {
        let gate = WarmGate::default();
        let route = super::super::tests::route(None);
        let (mut a, mut b) = (request("test"), request("test"));
        let first = futures_util::FutureExt::now_or_never(gate.eligible(&route, &mut a));
        assert!(first.unwrap().unwrap().is_none());
        assert!(gate.eligible(&route, &mut b).await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn retries_cannot_keep_another_stage_eligible() {
        let gate = WarmGate::default();
        let route = super::super::tests::route(None);
        let (mut a, mut b) = (request("test"), request("test"));
        assert!(gate.eligible(&route, &mut a).await.unwrap().is_none());
        assert!(gate.eligible(&route, &mut b).await.unwrap().is_some());
        tokio::time::advance(WARM_TTL * 3 / 4).await;
        assert!(gate.eligible(&route, &mut b).await.unwrap().is_some());
        tokio::time::advance(WARM_TTL * 3 / 4).await;
        assert!(gate.eligible(&route, &mut b).await.unwrap().is_none());
        assert!(gate.eligible(&route, &mut a).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn tools_alone_survive_off_thread_hashing() {
        let gate = WarmGate::default();
        let route = super::super::tests::route(None);
        let mut req = request("");
        req.system = None;
        let mut tool = inspect_tool();
        tool.parameters["description"] = serde_json::json!("schema".repeat(16384));
        req.tools = Some(vec![tool]);
        let expected = prefix_keys(&route, &req, None).unwrap();
        gate.prime(&route, &req);
        assert_eq!(
            gate.eligible(&route, &mut req).await.unwrap(),
            Some(expected)
        );
        assert_eq!(prefix_keys(&route, &req, None), Some(expected));
    }

    #[tokio::test]
    async fn large_request_survives_off_thread_hashing() {
        let gate = WarmGate::default();
        let route = super::super::tests::route(None);
        let mut req = request(&"large".repeat(32768));
        let expected = prefix_keys(&route, &req, Some(GUIDES.len())).unwrap();
        assert_ne!(expected.shared, expected.system);
        gate.prime(&route, &req);
        assert_eq!(
            with_guides(gate.eligible(&route, &mut req)).await.unwrap(),
            Some(expected)
        );
        assert_eq!(
            prefix_keys(&route, &req, None).unwrap().system,
            expected.system
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_leader_warms_all_matching_waiters() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(Some("medium"));
        let mut leader = gate.enter(&route, &request("")).await;
        assert!(leader.leader.is_some());
        assert_eq!(gate.states.lock().unwrap().entries.len(), 1);
        let second = request("");
        let waiter = gate.enter(&route, &second);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        leader.finish(true);
        let admitted = waiter.await;
        assert!(admitted.leader.is_none());
        assert!(admitted.waited > Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn only_one_leader_per_full_prompt_waits_on_shared_guides() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let first = request("patch A");
        let second = request("patch B");
        let mut initial = gate.enter(&route, &first).await;
        let b1 = gate.enter(&route, &second);
        let b2 = gate.enter(&route, &second);
        tokio::pin!(b1, b2);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(b1.as_mut().poll(&mut context).is_pending());
        assert!(b2.as_mut().poll(&mut context).is_pending());

        // Only B's leader subscribes to A. The sibling is already
        // waiting for B, so warming A won't wake it a second time.
        assert_eq!(initial.leader.as_ref().unwrap().receiver_count(), 1);
        initial.finish(true);
        let mut leader = b1.await;
        assert_eq!(leader.leader.as_ref().unwrap().receiver_count(), 1);
        assert_ne!(initial.group, leader.group);
        assert!(b2.as_mut().poll(&mut context).is_pending());
        assert!(gate.enter(&route, &first).await.leader.is_none());
        let other = gate.enter(&route, &request("patch C")).await;
        assert!(other.leader.is_some());
        assert_eq!(other.waited, Duration::ZERO);

        leader.finish(true);
        let sibling = b2.await;
        assert!(sibling.leader.is_none());
        assert_eq!(sibling.group, leader.group);
        assert_eq!(sibling.waited, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_queued_leader_releases_only_its_full_prompt() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let mut initial = gate.enter(&route, &request("patch A")).await;
        let second = request("patch B");
        let mut queued = Box::pin(gate.enter(&route, &second));
        let mut sibling = Box::pin(gate.enter(&route, &second));
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(queued.as_mut().poll(&mut context).is_pending());
        assert!(sibling.as_mut().poll(&mut context).is_pending());
        drop(queued);
        assert!(sibling.as_mut().poll(&mut context).is_pending());
        assert_eq!(initial.leader.as_ref().unwrap().receiver_count(), 1);
        initial.finish(true);
        let next = sibling.await;
        assert!(next.leader.is_some());
        assert_eq!(next.waited, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn both_levels_share_one_wait_deadline() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let initial = gate.enter(&route, &request("patch A")).await;
        let second = request("patch B");
        let mut leader = Box::pin(gate.enter(&route, &second));
        let waiter = gate.enter(&route, &second);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(leader.as_mut().poll(&mut context).is_pending());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(MAX_WAIT / 2).await;
        // The waiter takes over B and must now subscribe to A's guide
        // with only the second half of its original budget left.
        drop(leader);
        assert_eq!(initial.leader.as_ref().unwrap().receiver_count(), 0);
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        assert_eq!(initial.leader.as_ref().unwrap().receiver_count(), 1);
        let admitted = waiter.await;
        assert!(admitted.leader.is_some());
        assert_eq!(admitted.waited, MAX_WAIT);
        assert_ne!(admitted.group, initial.group);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_leader_elects_one_waiter() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(Some("medium"));
        let leader = gate.enter(&route, &request("one")).await;
        let second = request("two");
        let waiter = gate.enter(&route, &second);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        drop(leader);
        let next = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap();
        assert!(next.leader.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn cold_wait_timeout_bypasses_the_leader() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let leader = gate.enter(&route, &request("leader")).await;
        let pending_request = request("leader");
        let waiter = gate.enter(&route, &pending_request);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(MAX_WAIT + Duration::from_millis(1)).await;
        let admitted = waiter.await;
        assert!(admitted.leader.is_none());
        assert!(admitted.waited >= MAX_WAIT);
        drop(leader);
    }

    #[tokio::test(start_paused = true)]
    async fn warm_success_refreshes_both_keys_but_failure_does_not() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let prompt = request("patch A");
        gate.enter(&route, &prompt).await.finish(true);
        tokio::time::advance(WARM_TTL / 2).await;
        let mut hit = gate.enter(&route, &prompt).await;
        assert!(hit.leader.is_none());
        hit.finish(true);

        tokio::time::advance(WARM_TTL / 2).await;
        let mut next = gate.enter(&route, &prompt).await;
        assert!(next.leader.is_none());
        next.finish(false);
        tokio::time::advance(WARM_TTL / 2).await;
        assert!(gate.enter(&route, &prompt).await.leader.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_tail_leader_refreshes_shared_prefix_before_waking_waiters() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        gate.enter(&route, &request("patch A")).await.finish(true);
        let prompt = request("patch B");
        let mut leader = gate.enter(&route, &prompt).await;
        let waiter = gate.enter(&route, &prompt);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(WARM_TTL).await;
        leader.finish(true);
        let admitted = waiter.await;
        assert!(admitted.leader.is_none());
        assert_eq!(admitted.group, leader.group);
        assert_eq!(admitted.waited, WARM_TTL);
    }

    #[tokio::test(start_paused = true)]
    async fn late_success_leaves_another_leaders_reservation_intact() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let prompt = request("patch A");
        gate.enter(&route, &prompt).await.finish(true);
        let mut hit = gate.enter(&route, &prompt).await;
        tokio::time::advance(WARM_TTL).await;
        let mut leader = gate.enter(&route, &request("patch B")).await;
        hit.finish(true);
        // A is already warm. B still owns the guide reservation, so
        // cold C must wait for it even though A just completed.
        let warm = gate.enter(&route, &prompt).await;
        assert!(warm.leader.is_none());
        assert_eq!(warm.waited, Duration::ZERO);
        let cold = request("patch C");
        let waiter = gate.enter(&route, &cold);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        leader.finish(true);
        assert!(waiter.await.leader.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn admissions_prune_unrelated_expired_keys_and_keep_live_reservations() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let old = request("old");
        let recent = request("recent");
        let busy = request("busy");
        let key = |req| prefix_keys(&route, req, None).unwrap().system;
        gate.enter(&route, &old).await.finish(true);
        let leader = gate.enter(&route, &busy).await;
        tokio::time::advance(WARM_TTL / 2).await;
        gate.enter(&route, &recent).await.finish(true);
        tokio::time::advance(WARM_TTL / 2).await;
        let busy_keys = prefix_keys(&route, &busy, None).unwrap();
        assert!(gate.reserve(busy_keys, &mut Admission::default()).is_some());
        {
            let cache = gate.states.lock().unwrap();
            assert!(!cache.entries.contains_key(&key(&old)));
            assert!(matches!(
                cache.entries.get(&key(&recent)),
                Some(State::Warm(..))
            ));
        }
        tokio::time::advance(WARM_TTL / 2).await;
        let _new = gate.enter(&route, &request("new")).await;
        assert!(
            !gate
                .states
                .lock()
                .unwrap()
                .entries
                .contains_key(&key(&recent))
        );
        drop(leader);
    }

    #[tokio::test(start_paused = true)]
    async fn warm_entry_expires() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let prompt = request("");
        gate.enter(&route, &prompt).await.finish(true);
        assert!(gate.enter(&route, &prompt).await.leader.is_none());
        tokio::time::advance(WARM_TTL + Duration::from_millis(1)).await;
        assert!(gate.enter(&route, &prompt).await.leader.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_leader_elects_exactly_one_waiter() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let mut leader = gate.enter(&route, &request("leader")).await;
        let requests = [request("leader"), request("leader"), request("leader")];
        let mut waiters: Vec<_> = requests
            .iter()
            .map(|request| Box::pin(gate.enter(&route, request)))
            .collect();
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        for waiter in &mut waiters {
            assert!(waiter.as_mut().poll(&mut context).is_pending());
        }
        leader.finish(false);
        let mut replacement = None;
        let mut replacement_index = None;
        for (index, waiter) in waiters.iter_mut().enumerate() {
            if let std::task::Poll::Ready(admitted) = waiter.as_mut().poll(&mut context) {
                assert!(replacement.is_none());
                assert!(admitted.leader.is_some());
                replacement = Some(admitted);
                replacement_index = Some(index);
            }
        }
        assert!(replacement.is_some());
        replacement.unwrap().finish(true);
        for (index, waiter) in waiters.into_iter().enumerate() {
            if replacement_index != Some(index) {
                assert!(waiter.await.leader.is_none());
            }
        }
    }

    #[derive(Default)]
    struct BlockingProvider {
        started: Arc<Notify>,
        release: Arc<Notify>,
        calls: Arc<Mutex<Vec<String>>>,
        refresh: Option<Arc<Mutex<Vec<CodexRoute>>>>,
        refresh_at: Option<Instant>,
    }

    #[async_trait]
    impl AiProvider for BlockingProvider {
        async fn prepare(&self) -> Result<()> {
            if let Some(routes) = &self.refresh
                && self.refresh_at.is_none_or(|at| Instant::now() >= at)
            {
                routes.lock().unwrap()[0].effort = Some("medium".into());
            }
            Ok(())
        }

        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            let tail = request.system.as_ref().unwrap()[GUIDES.len()..].to_string();
            self.calls.lock().unwrap().push(tail.clone());
            if tail == "leader" {
                self.started.notify_one();
                self.release.notified().await;
            } else if tail == "warm" {
                let route = self
                    .refresh
                    .as_ref()
                    .map(|routes| routes.lock().unwrap()[0].clone())
                    .unwrap_or_else(|| super::super::tests::route(None));
                finish_primary(&route, true);
            }
            Ok(AiResponse {
                content: Some(tail),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "test".into(),
                context_window_size: 100_000,
            }
        }
    }

    fn catalog_provider(delay: Duration, permits: Arc<Semaphore>) -> ColdPrefixGateProvider {
        let routes = Arc::new(Mutex::new(vec![super::super::tests::route(None)]));
        let inner = Arc::new(BlockingProvider {
            refresh: Some(routes.clone()),
            refresh_at: Some(Instant::now() + delay),
            ..Default::default()
        });
        let limited = crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider::new(
            inner, permits,
        );
        ColdPrefixGateProvider::new(Arc::new(limited), Arc::default(), routes, None)
    }

    #[tokio::test]
    async fn catalog_recovery_warms_only_the_prepared_route() {
        let stale = super::super::tests::route(None);
        let admitted = catalog_provider(Duration::ZERO, Arc::new(Semaphore::new(1)));
        let gate = &admitted.gate;
        let prompt = request("warm");
        let prepared = super::super::tests::route(Some("medium"));
        gate.prime(&prepared, &prompt);
        admitted.generate_content(prompt.clone()).await.unwrap();
        assert!(gate.enter(&prepared, &prompt).await.leader.is_none());
        assert!(gate.enter(&stale, &prompt).await.leader.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn catalog_recovery_during_a_wait_rejoins_the_prepared_group() {
        let stale = super::super::tests::route(None);
        let prepared = super::super::tests::route(Some("medium"));
        let permits = Arc::new(Semaphore::new(1));
        let admitted = catalog_provider(Duration::from_secs(2), permits.clone());
        let gate = &admitted.gate;
        let prompt = request("warm");
        let mut old_leader = gate.enter(&stale, &prompt).await;
        let mut new_leader = gate.enter(&prepared, &prompt).await;
        let waiter = admitted.generate_content(prompt);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(Duration::from_secs(3)).await;
        old_leader.finish(true);
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        assert_eq!(permits.available_permits(), 1);
        new_leader.finish(true);
        assert_eq!(waiter.await.unwrap().content.as_deref(), Some("warm"));
    }

    #[tokio::test(start_paused = true)]
    async fn route_change_while_queued_releases_the_old_full_prompt() {
        let gate = Arc::new(WarmGate::default());
        let stale = super::super::tests::route(None);
        let prepared = super::super::tests::route(Some("medium"));
        let mut initial = gate.enter(&stale, &request("patch A")).await;
        let mut prompt = request("patch B");
        let mut route = stale.clone();
        gate.prime(&stale, &prompt);
        let old = prefix_keys(&stale, &prompt, None).unwrap().system;
        let waiter = with_guides(gate.enter_with_refresh(&mut route, &mut prompt, || {
            std::future::ready(Ok(prepared.clone()))
        }));
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        assert!(gate.states.lock().unwrap().entries.contains_key(&old));
        initial.finish(true);
        let admitted = waiter.await.unwrap();
        assert!(admitted.group.is_none());
        assert!(!gate.states.lock().unwrap().entries.contains_key(&old));
    }

    #[tokio::test(start_paused = true)]
    async fn changed_dispatch_route_releases_waiters_before_generation() {
        let gate = Arc::new(WarmGate::default());
        let stale = super::super::tests::route(None);
        let prepared = super::super::tests::route(Some("medium"));
        let prompt = request("patch A");
        let leader = gate.enter(&stale, &prompt).await;
        let follower = gate.enter(&stale, &prompt);
        tokio::pin!(follower);
        assert!(futures_util::poll!(&mut follower).is_pending());
        CURRENT_ADMISSION
            .scope((stale.clone(), RefCell::new(leader)), async {
                assert!(current_admission(&stale).1.is_some());
                assert!(current_admission(&prepared).1.is_none());
                let replacement = follower.await;
                assert!(replacement.leader.is_some());
                assert_eq!(replacement.waited, Duration::ZERO);
                finish_primary(&prepared, true);
                assert!(gate.enter(&prepared, &prompt).await.leader.is_some());
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn route_change_in_dispatch_queue_does_not_warm_either_prefix() {
        let stale = super::super::tests::route(None);
        let prepared = super::super::tests::route(Some("medium"));
        let permits = Arc::new(Semaphore::new(0));
        let admitted = catalog_provider(Duration::from_secs(2), permits.clone());
        let gate = &admitted.gate;
        let prompt = request("warm");
        gate.prime(&stale, &prompt);
        let waiter = admitted.generate_content(prompt.clone());
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        admitted.routes.lock().unwrap()[0] = prepared.clone();
        permits.add_permits(1);
        waiter.await.unwrap();
        assert!(gate.enter(&prepared, &prompt).await.leader.is_some());
        assert!(gate.enter(&stale, &prompt).await.leader.is_some());
    }

    #[tokio::test]
    async fn cold_waiters_leave_dispatch_capacity_for_unrelated_requests() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let inner: Arc<dyn AiProvider> = Arc::new(BlockingProvider {
            started: started.clone(),
            release: release.clone(),
            calls: calls.clone(),
            ..Default::default()
        });
        let permits = Arc::new(Semaphore::new(2));
        let limited: Arc<dyn AiProvider> = Arc::new(
            crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider::new(
                inner,
                permits.clone(),
            ),
        );
        let gate = Arc::new(WarmGate::default());
        for tail in ["leader", "matching"] {
            gate.prime(&super::super::tests::route(None), &request(tail));
        }
        let admitted: Arc<dyn AiProvider> = Arc::new(ColdPrefixGateProvider::new(
            limited,
            gate,
            Arc::new(Mutex::new(vec![super::super::tests::route(None)])),
            None,
        ));
        let leader = tokio::spawn({
            let admitted = admitted.clone();
            async move {
                with_guides(admitted.generate_content(request("leader")))
                    .await
                    .unwrap()
            }
        });
        started.notified().await;
        assert_eq!(permits.available_permits(), 1);

        let matching = request("matching");
        let waiter = with_guides(admitted.generate_content(matching));
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        assert_eq!(permits.available_permits(), 1);

        let mut unrelated = request("unrelated");
        unrelated.system.as_mut().unwrap().replace_range(0..1, "x");
        let reply =
            tokio::time::timeout(Duration::from_secs(1), admitted.generate_content(unrelated))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(reply.content.as_deref(), Some("unrelated"));
        release.notify_one();
        leader.await.unwrap();
        assert_eq!(waiter.await.unwrap().content.as_deref(), Some("matching"));
        assert_eq!(*calls.lock().unwrap(), ["leader", "unrelated", "matching"]);
    }

    #[tokio::test]
    async fn fallback_success_does_not_mark_a_primary_prefix_warm() {
        let gate = Arc::new(WarmGate::default());
        for tail in ["fallback-success", "warm"] {
            gate.prime(&super::super::tests::route(None), &request(tail));
        }
        let admitted = ColdPrefixGateProvider::new(
            Arc::new(BlockingProvider::default()),
            gate.clone(),
            Arc::new(Mutex::new(vec![super::super::tests::route(None)])),
            None,
        );
        admitted
            .generate_content(request("fallback-success"))
            .await
            .unwrap();
        let mut replacement = gate
            .enter(
                &super::super::tests::route(None),
                &request("fallback-success"),
            )
            .await;
        assert!(replacement.leader.is_some());
        replacement.finish(false);

        admitted.generate_content(request("warm")).await.unwrap();
        let already_warm = gate
            .enter(&super::super::tests::route(None), &request("warm"))
            .await;
        assert!(already_warm.leader.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn cold_wait_extends_an_idle_patch_deadline() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let mut leader = gate.enter(&route, &request("leader")).await;
        gate.prime(&route, &request("waiter"));
        let deadline = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(1)));
        let budget = Arc::new(crate::ai::backoff_provider::DeadlineBudget::new(deadline));
        let admitted = ColdPrefixGateProvider::new(
            Arc::new(BlockingProvider::default()),
            gate,
            Arc::new(Mutex::new(vec![route])),
            Some(budget.clone()),
        );
        let waiter = with_guides(admitted.generate_content(request("waiter")));
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(budget.current_deadline() > Instant::now());
        leader.finish(true);
        assert!(waiter.await.is_ok());
    }
}
