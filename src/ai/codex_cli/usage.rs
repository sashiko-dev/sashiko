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
use std::time::Instant;
use uuid::Uuid;

use super::CodexRoute;
use crate::ai::{AiRequest, AiRole, AiUsage};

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
    // Subtract the last completed turn, never the last progress notification.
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
        }
    }
}

/// Emit exactly one payload-free record per attempted turn, including when
/// the caller drops its future. Unknown counters are not zero-cost calls.
pub(super) struct Attempt {
    start: Instant,
    model: String,
    pub program: Option<super::CyberTier>,
    pub effort: Option<String>,
    conversation: Option<Uuid>,
    context: Option<String>,
    input_kind: &'static str,
    pub prompt_bytes: usize,
    pub continued: bool,
    pub replay_reason: Option<&'static str>,
    pub last_call: Option<Tokens>,
    pub tokens: Option<Tokens>,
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
            effort: provider.effort.clone(),
            conversation: request.conversation_id,
            context: context.map(str::to_owned),
            input_kind: match request.messages.last().map(|m| &m.role) {
                Some(AiRole::Tool) => "tool_result",
                Some(AiRole::User) if request.messages.len() > 1 => "follow_up",
                _ => "initial",
            },
            prompt_bytes: 0,
            continued: false,
            replay_reason: None,
            last_call: None,
            tokens: None,
            outcome: "cancelled",
        }
    }

    fn record(&self) -> Value {
        let t = self.tokens;
        json!({
            "model": self.model, "effort": self.effort, "transport": "daemon", "cyber_access_program": self.program,
            "conversation": self.conversation, "context": self.context,
            "input_kind": self.input_kind, "continued": self.continued,
            "replay_reason": self.replay_reason,
            "prompt_bytes": self.prompt_bytes,
            "outcome": self.outcome, "elapsed_ms": self.start.elapsed().as_millis(),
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
        attempt.replay_reason = Some("history_changed");
        attempt.last_call = Tokens::parse(&json!({
            "inputTokens":21,"cachedInputTokens":9,"cacheWriteInputTokens":2,"outputTokens":1
        }));
        attempt.tokens = Tokens::parse(&json!({"inputTokens":42, "outputTokens":10,
            "cachedInputTokens":20,"reasoningOutputTokens":4,"cacheWriteInputTokens":3}));
        assert_eq!(attempt.tokens.unwrap().usage().total_tokens, 52);
        let record = attempt.record();
        assert!(!record.to_string().contains("private"));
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
