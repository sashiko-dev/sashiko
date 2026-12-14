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

//! Pace only cache-cold Codex turns with a substantial shared input prefix.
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
            let admission = slot.borrow();
            let group = admission
                .group
                .filter(|_| prefix_route(admitted) == prefix_route(route));
            (admission.waited, group)
        })
        .unwrap_or_default()
}

pub(super) fn finish_primary(route: &CodexRoute, request: &AiRequest, warmed: bool) {
    // A fallback may take another full turn or be cancelled. Neither
    // should delay or undo publication of the primary's outcome.
    let _ = CURRENT_ADMISSION.try_with(|(admitted, slot)| {
        let mut admission = slot.borrow_mut();
        // The catalog can still change in the dispatch queue. Publish the
        // actual prefix as a non-leader, then release the stale reservation.
        let same_route = prefix_route(admitted) == prefix_route(route);
        if warmed
            && !same_route
            && let Some((gate, _)) = &admission.prefix
            && let Some(keys) = prefix_keys(route, request)
        {
            gate.finish(keys, None, true);
        }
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

    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        // Backoff prepares only once. A failed catalog lookup may be
        // retried after its cooldown, changing the route used for this turn.
        let mut route = self.prepared_route().await?;
        let _wait = self.budget.as_ref().map(|budget| {
            budget.on_wait_start();
            QuotaWaitGuard(budget.as_ref())
        });
        let admission = self
            .gate
            .enter_with_refresh(&mut route, &request, || self.prepared_route())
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

const PREFIX_BYTES: usize = 8 * 1024;
const MIN_SYSTEM_BYTES: usize = 4 * 1024;
// A Codex turn may remain active for the 15-minute idle timeout. Give its
// leader time to finish before releasing a burst of otherwise cold siblings.
const MAX_WAIT: Duration = Duration::from_secs(16 * 60);
const WARM_TTL: Duration = Duration::from_secs(240);

type Key = [u8; 32];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PrefixKeys {
    shared: Key,
    system: Key,
}

enum State {
    Warming(Arc<watch::Sender<bool>>, u64),
    Warm(Instant, u64),
}

enum Entry {
    Admit(Admission),
    Wait(watch::Receiver<bool>, u64),
}

#[derive(Default)]
struct PrefixStates {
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
        self.entries.retain(|_, state| {
            let State::Warm(at, _) = state else {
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
                Some(State::Warming(signal, group))
                    if leader.as_ref().is_some_and(|own| Arc::ptr_eq(own, signal)) =>
                {
                    if warmed {
                        let group = *group;
                        states.insert(key, State::Warm(now, group));
                    } else {
                        states.remove(&key);
                    }
                }
                Some(State::Warm(at, _)) if warmed => *at = now,
                None if warmed => {
                    // An expired key may have been pruned during the turn.
                    states.insert(key, State::Warm(now, self.groups.hash_one(key)));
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
    #[cfg(test)]
    async fn enter(self: &Arc<Self>, route: &CodexRoute, request: &AiRequest) -> Admission {
        self.enter_with_refresh(&mut route.clone(), request, || {
            std::future::ready(Ok(route.clone()))
        })
        .await
        .unwrap()
    }

    async fn enter_with_refresh<F: Future<Output = Result<CodexRoute>>>(
        self: &Arc<Self>,
        route: &mut CodexRoute,
        request: &AiRequest,
        refresh: impl Fn() -> F,
    ) -> Result<Admission> {
        let Some(mut keys) = prefix_keys(route, request) else {
            return Ok(Admission::default());
        };
        let started = Instant::now();
        let mut waited = Duration::ZERO;
        loop {
            match self.entry(keys) {
                Entry::Admit(mut admission) => {
                    admission.waited = waited;
                    if admission.leader.is_some() {
                        tracing::debug!(target: "sashiko::ai::wait", "codex_warm_leader {}", serde_json::json!({
                            "conversation": request.conversation_id,
                            "warm_group": admission.group.map(|id| format!("{id:016x}")),
                        }));
                    }
                    return Ok(admission);
                }
                Entry::Wait(mut receiver, id) => {
                    let group = Some(id);
                    let remaining = MAX_WAIT.saturating_sub(started.elapsed());
                    // Recheck the map after every notification. If a leader
                    // failed or was cancelled, just one waiter becomes the
                    // next leader instead of releasing the whole cold herd.
                    if !remaining.is_zero() {
                        let wait_started = Instant::now();
                        let mut trace = Wait::new("cold_prefix", request.conversation_id);
                        trace.warm_group = group;
                        let _ = trace
                            .run(tokio::time::timeout(
                                remaining,
                                receiver.wait_for(|&done| done),
                            ))
                            .await;
                        waited += wait_started.elapsed();
                        // A failed catalog lookup may recover while waiting.
                        // Rejoin the right group before taking a permit,
                        // keeping the original deadline across route changes.
                        let prepared = refresh().await?;
                        if prefix_route(route) != prefix_route(&prepared) {
                            *route = prepared;
                            let Some(updated) = prefix_keys(route, request) else {
                                return Ok(Admission {
                                    waited,
                                    group: None,
                                    prefix: None,
                                    leader: None,
                                });
                            };
                            keys = updated;
                        }
                        continue;
                    }
                    tracing::debug!("codex-cli: cold-prefix wait timed out");
                    return Ok(Admission {
                        waited,
                        group,
                        prefix: Some((Arc::clone(self), keys)),
                        leader: None,
                    });
                }
            }
        }
    }

    fn entry(self: &Arc<Self>, keys: PrefixKeys) -> Entry {
        let mut cache = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        cache.prune(Instant::now());
        let states = &mut cache.entries;
        // Reserve both cold keys atomically. Never hold a reservation while
        // waiting for another leader. Once the shared prefix is warm, each
        // new patch or scan chunk can warm its own system prompt in parallel.
        let mut cold = Vec::new();
        for key in [keys.shared, keys.system] {
            match states.get(&key) {
                Some(State::Warming(signal, group)) => {
                    return Entry::Wait(signal.subscribe(), *group);
                }
                Some(State::Warm(_, group)) => {
                    if key == keys.system && cold.is_empty() {
                        return Entry::Admit(Admission {
                            waited: Duration::ZERO,
                            group: Some(*group),
                            prefix: Some((Arc::clone(self), keys)),
                            leader: None,
                        });
                    }
                }
                _ if !cold.contains(&key) => cold.push(key),
                _ => {}
            }
        }
        let group = self.groups.hash_one(cold[0]);
        let (signal, _) = watch::channel(false);
        let signal = Arc::new(signal);
        for &key in &cold {
            states.insert(key, State::Warming(Arc::clone(&signal), group));
        }
        Entry::Admit(Admission {
            waited: Duration::ZERO,
            group: Some(group),
            prefix: Some((Arc::clone(self), keys)),
            leader: Some(signal),
        })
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

fn prefix_keys(route: &CodexRoute, request: &AiRequest) -> Option<PrefixKeys> {
    if request.messages.len() != 1 {
        return None;
    }
    let system = request.system.as_ref()?;
    if system.len() < MIN_SYSTEM_BYTES {
        return None;
    }
    // Codex registers stage tools in their supplied order before system
    // text. Equal source bytes here imply an equal rendered prompt prefix.
    let route_and_tools = serde_json::to_vec(&(prefix_route(route), &request.tools)).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(b"codex-cold-prefix-v1\0");
    hasher.update((route_and_tools.len() as u64).to_le_bytes());
    hasher.update(route_and_tools);
    let (prefix, tail) = system.as_bytes().split_at(system.len().min(PREFIX_BYTES));
    hasher.update(prefix);
    let shared = hasher.clone().finalize().into();
    hasher.update(tail);
    Some(PrefixKeys {
        shared,
        system: hasher.finalize().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{AiMessage, AiRole, AiTool};
    use std::future::Future;
    use std::task::Context;
    use tokio::sync::{Notify, Semaphore};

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
            let Entry::Admit(mut admission) = gate.entry(keys) else {
                panic!("warm prefix unexpectedly blocked");
            };
            admission.finish(true);
        }
        assert!(matches!(
            gate.states.lock().unwrap().entries.get(&first),
            Some(State::Warm(..))
        ));
    }

    fn request(tail: &str) -> AiRequest {
        AiRequest {
            system: Some(format!("{}{}", "s".repeat(PREFIX_BYTES), tail)),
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

    #[test]
    fn groups_shared_prefix_but_not_different_routes_or_followups() {
        let route = super::super::tests::route(Some("medium"));
        let first = request("one");
        let second = request("two");
        let keys = prefix_keys(&route, &first).unwrap();
        let other_tail = prefix_keys(&route, &second).unwrap();
        assert_eq!(keys.shared, other_tail.shared);
        assert_ne!(keys.system, other_tail.system);
        let separate = |route: &CodexRoute, request: &AiRequest| {
            let other = prefix_keys(route, request).unwrap();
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
        with_tool.tools = Some(vec![AiTool {
            name: "inspect".into(),
            description: "Read source".into(),
            parameters: serde_json::json!({"type":"object"}),
        }]);
        separate(&route, &with_tool);

        let mut followup = first.clone();
        followup.messages.push(followup.messages[0].clone());
        assert!(prefix_keys(&route, &followup).is_none());
        let mut short = first;
        short.system = Some("short".into());
        assert!(prefix_keys(&route, &short).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn one_leader_warms_all_matching_waiters() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(Some("medium"));
        let mut leader = gate.enter(&route, &request("one")).await;
        assert!(leader.leader.is_some());
        let second = request("one");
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
    async fn each_system_tail_gets_one_leader_after_shared_warmup() {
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

        initial.finish(true);
        let mut leader = b1.await;
        assert!(leader.leader.is_some());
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
    async fn both_levels_share_one_wait_deadline() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let mut initial = gate.enter(&route, &request("patch A")).await;
        let second = request("patch B");
        let waiter = gate.enter(&route, &second);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(MAX_WAIT / 2).await;
        initial.finish(true);
        let leader = gate.enter(&route, &second).await;
        assert!(leader.leader.is_some());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        let admitted = waiter.await;
        assert!(admitted.leader.is_none());
        assert_eq!(admitted.waited, MAX_WAIT);
        assert_eq!(admitted.group, leader.group);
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
        let pending_request = request("waiter");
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
        let waiter = gate.enter(&route, &prompt);
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        leader.finish(true);
        assert!(waiter.await.leader.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn admissions_prune_unrelated_expired_keys_and_keep_live_reservations() {
        let gate = Arc::new(WarmGate::default());
        let route = super::super::tests::route(None);
        let old = request("old");
        let recent = request("recent");
        let busy = request("busy");
        let key = |req| prefix_keys(&route, req).unwrap().system;
        gate.enter(&route, &old).await.finish(true);
        let leader = gate.enter(&route, &busy).await;
        tokio::time::advance(WARM_TTL / 2).await;
        gate.enter(&route, &recent).await.finish(true);
        tokio::time::advance(WARM_TTL / 2).await;
        assert!(matches!(
            gate.entry(prefix_keys(&route, &busy).unwrap()),
            Entry::Wait(..)
        ));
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
            let tail = request.system.as_ref().unwrap()[PREFIX_BYTES..].to_string();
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
                finish_primary(&route, &request, true);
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
        admitted.generate_content(prompt.clone()).await.unwrap();
        let prepared = super::super::tests::route(Some("medium"));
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
    async fn route_change_in_dispatch_queue_only_warms_the_dispatched_prefix() {
        let stale = super::super::tests::route(None);
        let prepared = super::super::tests::route(Some("medium"));
        let permits = Arc::new(Semaphore::new(0));
        let admitted = catalog_provider(Duration::from_secs(2), permits.clone());
        let gate = &admitted.gate;
        let prompt = request("warm");
        let waiter = admitted.generate_content(prompt.clone());
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        admitted.routes.lock().unwrap()[0] = prepared.clone();
        permits.add_permits(1);
        waiter.await.unwrap();
        assert!(gate.enter(&prepared, &prompt).await.leader.is_none());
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
        let admitted: Arc<dyn AiProvider> = Arc::new(ColdPrefixGateProvider::new(
            limited,
            Arc::new(WarmGate::default()),
            Arc::new(Mutex::new(vec![super::super::tests::route(None)])),
            None,
        ));
        let leader = tokio::spawn({
            let admitted = admitted.clone();
            async move { admitted.generate_content(request("leader")).await.unwrap() }
        });
        started.notified().await;
        assert_eq!(permits.available_permits(), 1);

        let matching = request("matching");
        let waiter = admitted.generate_content(matching);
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
        let deadline = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(1)));
        let budget = Arc::new(crate::ai::backoff_provider::DeadlineBudget::new(deadline));
        let admitted = ColdPrefixGateProvider::new(
            Arc::new(BlockingProvider::default()),
            gate,
            Arc::new(Mutex::new(vec![route])),
            Some(budget.clone()),
        );
        let waiter = admitted.generate_content(request("waiter"));
        tokio::pin!(waiter);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(waiter.as_mut().poll(&mut context).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(budget.current_deadline() > Instant::now());
        leader.finish(true);
        assert!(waiter.await.is_ok());
    }
}
