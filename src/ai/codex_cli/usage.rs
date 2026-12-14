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

//! Per-turn accounting for the Codex app-server daemon.

use serde_json::{Value, json};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use uuid::Uuid;

use super::{CodexRoute, lock_unpoisoned};
use crate::ai::{AiRequest, AiRole, AiTool, AiUsage};

#[derive(Clone, Copy, Debug)]
pub(super) struct Tokens {
    input: usize,
    output: usize,
    cached: Option<usize>,
    written: Option<usize>,
    reasoning: Option<usize>,
}

impl Tokens {
    pub fn parse(value: &Value) -> Option<Self> {
        let count = |key: &str| {
            let n = value.get(key)?.as_u64()?;
            usize::try_from(n).ok()
        };
        let input = count("inputTokens")?;
        let output = count("outputTokens")?;
        input.checked_add(output)?;
        Some(Self {
            input,
            output,
            cached: count("cachedInputTokens").filter(|n| *n <= input),
            written: count("cacheWriteInputTokens").filter(|n| *n <= input),
            reasoning: count("reasoningOutputTokens").filter(|n| *n <= output),
        })
    }

    // A thread reports cumulative totals, possibly multiple times per turn.
    // Subtract the last reported session step (tool or answer), never the
    // last progress notification.
    pub fn since(self, previous: Option<Self>) -> Option<Self> {
        let Some(old) = previous else {
            return Some(self);
        };
        let input = self.input.checked_sub(old.input)?;
        let output = self.output.checked_sub(old.output)?;
        let delta = |new: Option<usize>, old: Option<usize>, limit| {
            new?.checked_sub(old?).filter(|n| *n <= limit)
        };
        Some(Self {
            input,
            output,
            cached: delta(self.cached, old.cached, input),
            written: delta(self.written, old.written, input),
            reasoning: delta(self.reasoning, old.reasoning, output),
        })
    }

    pub fn usage(self) -> AiUsage {
        AiUsage {
            prompt_tokens: self.input,
            completion_tokens: self.output,
            total_tokens: self.input + self.output,
            cached_tokens: self.cached.filter(|n| *n > 0),
            reasoning_tokens: self.reasoning,
        }
    }
}

/// Compare rendered prefixes within one process without retaining text or
/// publishing a stable fingerprint. Never use this for a reuse decision.
#[derive(Clone, Copy)]
pub(super) struct Prefix {
    bytes: usize,
    group: u64,
}

impl Prefix {
    pub fn new(text: &str, tools: &[AiTool]) -> Option<Self> {
        static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        if text.is_empty() && tools.is_empty() {
            return None;
        }
        // Declarations are sent separately from the text. Include them in
        // the group key without charging them to the prompt's byte count.
        let mut hasher = KEY.build_hasher();
        for tool in tools {
            (&tool.name, &tool.description, &tool.parameters).hash(&mut hasher);
        }
        text.hash(&mut hasher);
        Some(Self {
            bytes: text.len(),
            group: hasher.finish(),
        })
    }
}

struct Charges {
    total: Option<AiUsage>,
    by_model: Vec<(String, AiUsage)>,
    report: Option<crate::ai::FailedUsageReporter>,
}

/// The caller and the detached turn share one set of charges. On cancellation
/// either task can finish first, so report failures only on the last drop.
pub(super) struct RequestUsage(Arc<Mutex<Charges>>);

impl RequestUsage {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Charges {
            total: None,
            by_model: Vec::new(),
            report: crate::ai::FAILED_USAGE.try_with(Arc::clone).ok(),
        })))
    }

    pub fn track(&self, attempt: &mut Attempt) {
        attempt.charges = Some(self.0.clone());
    }

    pub fn finish(&self, response: &mut crate::ai::AiResponse) -> Vec<(String, AiUsage)> {
        let mut charges = lock_unpoisoned(&self.0);
        response.usage = charges.total.take();
        std::mem::take(&mut charges.by_model)
    }
}

impl Drop for Charges {
    fn drop(&mut self) {
        let Some(report) = &self.report else { return };
        // A successful response already took its charges.
        for (model, usage) in self.by_model.drain(..) {
            if usage.total_tokens > 0 {
                report(model, usage);
            }
        }
    }
}

/// Emit exactly one payload-free record per attempted turn, including when
/// the caller drops its future. Unknown counters are not zero-cost calls.
pub(super) struct Attempt {
    start: Instant,
    model: String,
    pub program: Option<super::CyberTier>,
    pub has_next_route: bool,
    // The daemon may report an account default even when the route
    // requested no override. Only the requested value is a constraint.
    pub requested_effort: Option<String>,
    pub observed_effort: Option<String>,
    pub conversation: Option<Uuid>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    context: Option<String>,
    input_kind: &'static str,
    pub prompt_bytes: usize,
    pub prefix: Option<Prefix>,
    pub continued: bool,
    pub replay_reason: Option<&'static str>,
    pub last_call: Option<Tokens>,
    pub tokens: Option<Tokens>,
    pub unattributed: bool,
    charges: Option<Arc<Mutex<Charges>>>,
    pub outcome: &'static str,
}

impl Attempt {
    pub fn new(provider: &CodexRoute, request: &AiRequest) -> Self {
        // Other context tags may contain source paths. Log only numeric IDs.
        let context = request.context_tag.as_deref().map(str::trim).filter(|s| {
            s.len() <= 80
                && s.starts_with("[ps:")
                && s.ends_with(']')
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || b"[ps: ]".contains(&b))
        });
        Self {
            start: Instant::now(),
            model: provider.model.clone(),
            program: provider.pass_cyber_tier.then_some(provider.cyber_tier),
            has_next_route: false,
            requested_effort: provider.effort.clone(),
            observed_effort: None,
            conversation: request.conversation_id,
            thread_id: None,
            turn_id: None,
            context: context.map(str::to_owned),
            input_kind: match request.messages.last().map(|m| &m.role) {
                Some(AiRole::Tool) => "tool_result",
                Some(AiRole::User) if request.messages.len() > 1 => "follow_up",
                _ => "initial",
            },
            prompt_bytes: 0,
            prefix: None,
            continued: false,
            replay_reason: None,
            last_call: None,
            tokens: None,
            unattributed: false,
            charges: None,
            outcome: "cancelled",
        }
    }

    // Publish before waking a tool caller, or on drop for a final result.
    pub fn account(&mut self) {
        let Some(charges) = self.charges.take() else {
            return;
        };
        let mut charges = lock_unpoisoned(&charges);
        let usage = self.tokens.map(Tokens::usage);
        if let Some(count) = &usage {
            charges.total.get_or_insert_default().accumulate(count);
        }
        let model = if self.unattributed && usage.is_some() {
            // Keep the actual model in the response provenance, but never
            // assign all of a multi-model interval to the last respondent.
            charges
                .by_model
                .push((self.model.clone(), AiUsage::default()));
            crate::ai::UNATTRIBUTED_USAGE.to_owned()
        } else {
            self.model.clone()
        };
        charges.by_model.push((model, usage.unwrap_or_default()));
    }

    fn record(&self) -> Value {
        let t = self.tokens;
        json!({
            "model": self.model, "effort": self.observed_effort.as_deref().or(self.requested_effort.as_deref()),
            "transport": "daemon", "cyber_access_program": self.program,
            "conversation": self.conversation, "context": self.context,
            "thread": self.thread_id, "turn": self.turn_id,
            "input_kind": self.input_kind, "continued": self.continued,
            "replay_reason": self.replay_reason,
            "prompt_bytes": self.prompt_bytes,
            "prefix_bytes": self.prefix.map(|p| p.bytes),
            "prefix_group": self.prefix.map(|p| format!("{:016x}", p.group)),
            "outcome": self.outcome, "elapsed_ms": self.start.elapsed().as_millis(),
            "unattributed": self.unattributed && t.is_some(),
            "input": t.map(|n| n.input), "cached_input": t.and_then(|n| n.cached),
            "uncached_input": t.and_then(|n| Some(n.input - n.cached?)),
            "cache_write_input": t.and_then(|n| n.written),
            "last_call_input": self.last_call.map(|n| n.input),
            "last_call_cached_input": self.last_call.and_then(|n| n.cached),
            "last_call_cache_write_input": self.last_call.and_then(|n| n.written),
            "output": t.map(|n| n.output), "reasoning_output": t.and_then(|n| n.reasoning),
        })
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.account();
        tracing::debug!(target: "sashiko::ai::usage", "codex_usage {}", self.record());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_overflow_and_unknown_or_impossible_cache_deltas() {
        assert!(Tokens::parse(&json!({"inputTokens":u64::MAX, "outputTokens":1})).is_none());
        let total = |input, cached: Option<usize>| {
            Tokens::parse(&json!({"inputTokens":input, "outputTokens":10,
                "cachedInputTokens":cached}))
            .unwrap()
        };
        let new = total(110, Some(50));
        for baseline in [Some(20), None, Some(51), Some(101)] {
            let turn = new.since(Some(total(100, baseline))).unwrap();
            assert_eq!(turn.cached, None);
            assert_eq!(turn.usage().total_tokens, 10);
        }
        assert!(new.since(Some(total(111, Some(50)))).is_none());
        assert_eq!(
            new.since(Some(total(100, Some(41)))).unwrap().cached,
            Some(9)
        );
    }

    #[test]
    fn usage_is_payload_free_and_does_not_charge_reasoning_twice() {
        let mut req = AiRequest {
            context_tag: Some("[scan:private]".into()),
            system: Some("private".into()),
            ..Default::default()
        };
        let provider = super::super::tests::route(Some("medium"));
        let mut attempt = Attempt::new(&provider, &req);
        assert!(attempt.record()["input"].is_null());
        assert!(attempt.record()["replay_reason"].is_null());
        assert!(attempt.record()["prefix_group"].is_null());
        assert!(attempt.record()["prefix_bytes"].is_null());
        attempt.prefix = Prefix::new("private", &[]);
        attempt.replay_reason = Some("history_changed");
        attempt.last_call = Tokens::parse(&json!({
            "inputTokens":21,"cachedInputTokens":9,"cacheWriteInputTokens":2,"outputTokens":1
        }));
        attempt.tokens = Tokens::parse(&json!({"inputTokens":42, "outputTokens":10,
            "cachedInputTokens":20,"reasoningOutputTokens":4,"cacheWriteInputTokens":3}));
        assert_eq!(attempt.tokens.unwrap().usage().total_tokens, 52);
        let record = attempt.record();
        assert!(!record.to_string().contains("private"));
        assert_eq!(record["prefix_bytes"], 7);
        assert_eq!(record["prefix_group"].as_str().unwrap().len(), 16);
        attempt.prefix = Prefix::new("private", &[]);
        assert_eq!(record["prefix_group"], attempt.record()["prefix_group"]);
        attempt.prefix = Prefix::new("changed", &[]);
        assert_ne!(record["prefix_group"], attempt.record()["prefix_group"]);
        assert!(Prefix::new("", &[]).is_none());
        let tools = [AiTool {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
        }];
        attempt.prefix = Prefix::new("private", &tools);
        assert_eq!(record["prefix_bytes"], attempt.record()["prefix_bytes"]);
        assert_ne!(record["prefix_group"], attempt.record()["prefix_group"]);
        assert_eq!(record["transport"], "daemon");
        assert_eq!(record["replay_reason"], "history_changed");
        assert_eq!(record["last_call_input"], 21);
        assert_eq!(record["last_call_cached_input"], 9);
        assert_eq!(record["last_call_cache_write_input"], 2);
        assert_eq!(record["continued"], false);
        assert_eq!(record["uncached_input"], 22);
        assert_eq!(record["reasoning_output"], 4);
        assert_eq!(record["cache_write_input"], 3);
        req.context_tag = Some("[ps:1 p:2] ".into());
        assert_eq!(
            Attempt::new(&provider, &req).record()["context"],
            "[ps:1 p:2]"
        );
    }
}
