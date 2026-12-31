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
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use tokio::task::JoinError;
use uuid::Uuid;

use super::{CodexRoute, lock_unpoisoned};
use crate::ai::{AiRequest, AiRole, AiTool, AiUsage, get_log_prefix, wait_trace};

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(super) struct Tokens {
    input: usize,
    output: usize,
    cached: Option<usize>,
    written: Option<usize>,
    reasoning: Option<usize>,
}

impl Tokens {
    pub fn has_progress(self) -> bool {
        self.input != 0 || self.output != 0
    }

    /// Repeated snapshots may fill gaps, but must not replace known
    /// counters or mix details from two different calls.
    pub fn fill_missing(&mut self, other: Self) {
        if self.input == other.input && self.output == other.output {
            self.cached = self.cached.or(other.cached);
            self.written = self.written.or(other.written);
            self.reasoning = self.reasoning.or(other.reasoning);
        }
    }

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

// A dispatch can be absent while the session runs a tool. The reader
// must still count and trace incoming text for the following dispatch.
#[derive(Default, Clone, Copy)]
pub(super) struct Stream {
    count: u64,
    bytes: u64,
    retries: u64,
}

impl Stream {
    pub fn delta(&mut self, text: &str) {
        self.count = self.count.saturating_add(1);
        self.bytes = self.bytes.saturating_add(text.len() as u64);
    }

    pub fn retry(&mut self) {
        self.retries = self.retries.saturating_add(1);
    }

    pub fn accumulate(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.retries = self.retries.saturating_add(other.retries);
    }

    pub fn publish(&self) {
        wait_trace::deltas(self.count, self.bytes);
    }
}

#[derive(Default)]
pub(super) struct TurnTrace {
    stream: bool,
    messages: bool,
    writer: Option<Arc<tokio::sync::Mutex<VisibleTrace>>>,
}

// Keep the caller's trace filters and writer on the blocking pool.
async fn trace_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, JoinError> {
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || tracing::dispatcher::with_default(&dispatch, work)).await
}

struct VisibleTrace {
    start: Instant,
    model: String,
    conversation: Option<Uuid>,
    context: Option<String>,
    thread: Option<String>,
    turn: String,
    request: u64,
    seq: u64,
    early: Option<EarlyTrace>,
}

// Matching the acknowledgement is essential even for debugging. Spill
// large early traces to a private, automatically removed file instead
// of retaining a second, unbounded copy of the notification stream.
#[derive(Default)]
struct EarlyTrace {
    bytes: Vec<u8>,
    // Close the file before returning its space to concurrent turns.
    spill: Option<(std::fs::File, Reservation)>,
}

static SPOOLED: AtomicU64 = AtomicU64::new(0);

struct Reservation {
    total: &'static AtomicU64,
    bytes: u64,
}

impl Reservation {
    fn new(total: &'static AtomicU64) -> Self {
        Self { total, bytes: 0 }
    }

    fn reserve(&mut self, bytes: u64, available: u64) -> io::Result<()> {
        // Leave space to replay all outstanding traces to a log on the
        // same filesystem. This affects diagnostics only, not RPC traffic.
        self.total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                held.checked_add(bytes)
                    .filter(|total| *total <= available / 2)
            })
            .map_err(|_| io::Error::other("insufficient temporary space for Codex trace"))?;
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.total.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl Drop for EarlyTrace {
    fn drop(&mut self) {
        // Cancellation and stale turns can discard a spill on the reader
        // task. Reclaiming an unlinked file can block on filesystem I/O.
        if let Some(spill) = self.spill.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn_blocking(move || drop(spill));
        }
    }
}

impl EarlyTrace {
    fn spill(&mut self) -> io::Result<()> {
        if self.bytes.len() < 64 * 1024 {
            return Ok(());
        }
        // Keep ownership on this blocking worker if any operation fails.
        let mut spill = match self.spill.take() {
            Some(spill) => spill,
            None => (tempfile::tempfile()?, Reservation::new(&SPOOLED)),
        };
        let (file, reservation) = &mut spill;
        let fs = rustix::fs::fstatvfs(&*file)?;
        reservation.reserve(
            self.bytes.len() as u64,
            fs.f_bavail.saturating_mul(fs.f_frsize),
        )?;
        file.write_all(&std::mem::take(&mut self.bytes))?;
        self.spill = Some(spill);
        Ok(())
    }

    fn replay(mut self, cancelled: impl Fn() -> bool) -> io::Result<()> {
        let mut spill = self.spill.take();
        let mut source: Box<dyn Read + '_> = Box::new(self.bytes.as_slice());
        if let Some((file, _)) = &mut spill {
            file.rewind()?;
            source = Box::new(file.chain(source));
        }
        let mut lines = BufReader::new(source).lines();
        while !cancelled()
            && let Some(line) = lines.next()
        {
            let line = line?;
            if let Some(record) = line.get(1..) {
                VisibleTrace::publish(line.starts_with('s'), record);
            }
        }
        Ok(())
    }
}

impl VisibleTrace {
    fn publish(stream: bool, record: &str) {
        if stream {
            tracing::trace!(target: "sashiko::ai::codex_stream", "codex_stream {}", record);
        } else {
            tracing::trace!(target: "sashiko::ai::codex_messages", "codex_message {}", record);
        }
    }

    fn emit(&mut self, stream: bool, mut record: Value) {
        record["conversation"] = json!(self.conversation);
        record["model"] = json!(self.model);
        record["elapsed_ms"] = json!(self.start.elapsed().as_millis());
        record["thread"] = json!(self.thread);
        record["turn"] = json!(self.turn);
        record["request_id"] = json!(self.request);
        if !stream {
            self.seq += 1;
            record["seq"] = json!(self.seq);
        }
        if let Some(early) = &mut self.early {
            early.bytes.push(if stream { b's' } else { b'm' });
            serde_json::to_writer(&mut early.bytes, &record).expect("JSON value to Vec");
            early.bytes.push(b'\n');
        } else {
            Self::publish(stream, &record.to_string());
        }
    }
}

impl TurnTrace {
    // Move the payload to the worker and back instead of copying it on
    // the runtime. Await one record at a time to preserve wire order and
    // apply backpressure without an extra notification queue.
    async fn record<T: Send + 'static>(
        &mut self,
        payload: T,
        emit: impl FnOnce(&mut VisibleTrace, &T) + Send + 'static,
    ) -> Result<T, JoinError> {
        let Some(writer) = &self.writer else {
            return Ok(payload);
        };
        // A retry may outlive the cleanup timer that cancels this await.
        // Leave the writer on the turn and give the blocking task the guard
        // so the next record waits asynchronously for this write to finish.
        let mut trace = writer.clone().lock_owned().await;
        let (result, payload) = trace_blocking(move || {
            emit(&mut trace, &payload);
            let result = trace.early.as_mut().map(EarlyTrace::spill).transpose();
            if result.is_err() {
                // Free the failed buffer on this worker too.
                trace.early = None;
            }
            (result, payload)
        })
        .await?;
        if let Err(error) = result {
            *self = Self::default();
            tracing::warn!(%error, "{}Unable to buffer early Codex trace; disabling turn trace", get_log_prefix());
        }
        Ok(payload)
    }

    pub async fn acknowledge(&mut self) -> Result<(), JoinError> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let mut trace = writer.clone().lock_owned().await;
        let messages = self.messages;
        // Dropping the waiter cannot abort a blocking write, but it must
        // stop the worker from replaying the rest after cancellation.
        let (cancel, _guard) = tokio::sync::oneshot::channel::<()>();
        let result = trace_blocking(move || {
            let result = trace
                .early
                .take()
                .map(|early| early.replay(|| cancel.is_closed()))
                .transpose();
            if messages && !cancel.is_closed() {
                trace.emit(false, json!({"event":"turn/ack"}));
            }
            result
        })
        .await?;
        if let Err(error) = result {
            tracing::warn!(%error, "{}Unable to replay early Codex trace", get_log_prefix());
        }
        Ok(())
    }

    pub async fn tool_result(
        &mut self,
        rpc: Value,
        text: String,
    ) -> Result<(Value, String), JoinError> {
        if !self.messages {
            return Ok((rpc, text));
        }
        self.record((rpc, text), |trace, (rpc, text)| {
            trace.emit(
                false,
                json!({"event":"tool/result","rpc_id":rpc,"text":text}),
            );
        })
        .await
    }

    // The turn must own its error before the writer can yield. Leave
    // only the fields used by the trace, without copying the full error.
    pub fn take_error(&self, params: &mut Value) -> Value {
        let error = params["error"].take();
        if self.messages {
            params["error"] = json!({
                "message":error["message"].as_str(), "code":error["code"].as_i64()
            });
        }
        error
    }

    pub async fn notification(
        &mut self,
        label: &'static str,
        event: Value,
        delta: Option<(u64, usize, Stream)>,
    ) -> Result<Value, JoinError> {
        // Ignore untraced items and private deltas before dispatching work.
        let messages = self.messages && super::protocol::relevant_notification(&event);
        let delta = delta.filter(|_| self.stream);
        if !messages && delta.is_none() {
            return Ok(event);
        }
        self.record(event, move |trace, event| {
            if messages {
                trace.notification(label, event);
            }
            if let Some((wait_id, message_index, stats)) = delta {
                trace.emit(true, json!({
                    "wait_id":wait_id, "context":trace.context,
                    "retry":stats.retries, "message_index":message_index,
                    "delta_count":stats.count, "delta_bytes":stats.bytes, "delta":event["params"]["delta"],
                }));
            }
        }).await
    }
}

impl VisibleTrace {
    fn notification(&mut self, label: &str, event: &Value) {
        let p = &event["params"];
        let item = &p["item"];
        let error = |err: &Value| err["message"].as_str().map(crate::utils::redact_secret);
        let mut record = match label {
            "item/tool/call" => json!({
                "rpc_id":event["id"], "call_id":p["callId"], "name":p["tool"], "arguments":p["arguments"],
            }),
            "item/agentMessage/delta" => json!({"item_id":p["itemId"],"delta":p["delta"].as_str()}),
            "item/started" | "item/completed" if item["type"] == "agentMessage" => json!({
                "item_id":item["id"],"phase":item["phase"].as_str(),"text":item["text"].as_str(),
            }),
            "thread/tokenUsage/updated" => json!({
                "total":Tokens::parse(&p["tokenUsage"]["total"]),
                "last":Tokens::parse(&p["tokenUsage"]["last"]),
            }),
            "retry" | "error" => {
                json!({"message":error(&p["error"]),"code":p["error"]["code"].as_i64()})
            }
            "turn/completed" => json!({
                "status":p["turn"]["status"].as_str(), "message":error(&p["turn"]["error"]),
            }),
            _ => return,
        };
        record["event"] = json!(label);
        self.emit(false, record);
    }
}

/// Emit exactly one payload-free record per attempted turn, including when
/// the caller drops its future. Unknown counters are not zero-cost calls.
pub(super) struct Attempt {
    start: Instant,
    pub model: String,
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
    pub wait_id: Option<u64>,
    pub trace_stream: bool,
    pub trace_messages: bool,
    pub stream: Stream,
    input_kind: &'static str,
    pub prompt_bytes: usize,
    pub warm_wait_ms: u128,
    pub warm_group: Option<u64>,
    pub prefix: Option<Prefix>,
    pub continued: bool,
    pub cache_parent: Option<super::protocol::CacheParent>,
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
        let mut attempt = Self::start(
            request.conversation_id,
            context.map(str::to_owned),
            match request.messages.last().map(|m| &m.role) {
                Some(AiRole::Tool) => "tool_result",
                Some(AiRole::User) if request.messages.len() > 1 => "follow_up",
                _ => "initial",
            },
        );
        attempt.model.clone_from(&provider.model);
        attempt.program = provider.pass_cyber_tier.then_some(provider.cyber_tier);
        attempt.requested_effort.clone_from(&provider.effort);
        attempt
    }

    // The tool was already published. Charge any later progress to its
    // owner, even if the caller abandons synthesis during the interrupt.
    pub fn interruption(&self) -> Self {
        let mut attempt = Self::start(self.conversation, self.context.clone(), "interrupt");
        attempt.charges.clone_from(&self.charges);
        attempt.outcome = "interrupted";
        attempt
    }

    fn start(
        conversation: Option<Uuid>,
        context: Option<String>,
        input_kind: &'static str,
    ) -> Self {
        Self {
            start: Instant::now(),
            model: String::new(),
            program: None,
            has_next_route: false,
            requested_effort: None,
            observed_effort: None,
            conversation,
            thread_id: None,
            turn_id: None,
            context,
            wait_id: None,
            trace_stream: std::env::var_os("SASHIKO_CODEX_TRACE_STREAM").is_some_and(|v| v == "1"),
            trace_messages: std::env::var_os("SASHIKO_CODEX_TRACE_MESSAGES")
                .is_some_and(|v| v == "1"),
            stream: Stream::default(),
            input_kind,
            prompt_bytes: 0,
            warm_wait_ms: 0,
            warm_group: None,
            prefix: None,
            continued: false,
            cache_parent: None,
            replay_reason: None,
            last_call: None,
            tokens: None,
            unattributed: false,
            charges: None,
            outcome: "cancelled",
        }
    }

    // Serialize delivery with RequestUsage::finish. A cancelled send
    // leaves the charge with the actor until cleanup has drained usage.
    pub fn account_if(&mut self, deliver: impl FnOnce() -> bool) -> bool {
        let Some(charges) = &self.charges else {
            return deliver();
        };
        let mut charges = lock_unpoisoned(charges);
        if !deliver() {
            return false;
        }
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
        drop(charges);
        self.charges = None;
        true
    }

    fn messages_enabled(&self) -> bool {
        self.trace_messages
            && tracing::enabled!(target: "sashiko::ai::codex_messages", tracing::Level::TRACE)
    }

    pub async fn encode_input(&self, request: Value) -> Result<String, JoinError> {
        let trace = self
            .messages_enabled()
            .then(|| (self.conversation, self.model.clone()));
        trace_blocking(move || {
            if let Some((conversation, model)) = trace {
                let params = &request["params"];
                let method = &request["method"];
                let text = if method == "thread/inject_items" {
                    &params["items"][0]["content"][0]["text"]
                } else {
                    &params["input"][0]["text"]
                };
                tracing::trace!(target: "sashiko::ai::codex_messages", "codex_message {}", json!({
                    "conversation": conversation, "thread": params["threadId"], "request_id": request["id"],
                    "model": model, "seq": 0, "event": method, "text": text,
                }));
            }
            request.to_string()
        }).await
    }

    pub fn turn_trace(&self, id: &str, request: u64) -> TurnTrace {
        let stream = self.trace_stream
            && tracing::enabled!(target: "sashiko::ai::codex_stream", tracing::Level::TRACE);
        let messages = self.messages_enabled();
        let writer = (stream || messages).then(|| {
            Arc::new(tokio::sync::Mutex::new(VisibleTrace {
                start: self.start,
                model: self.model.clone(),
                conversation: self.conversation,
                context: self.context.clone(),
                thread: self.thread_id.clone(),
                turn: id.to_owned(),
                request,
                seq: 0,
                early: Some(EarlyTrace::default()),
            }))
        });
        TurnTrace {
            stream,
            messages,
            writer,
        }
    }

    fn record(&self) -> Value {
        let t = self.tokens;
        json!({
            "model": self.model, "effort": self.observed_effort.as_deref().or(self.requested_effort.as_deref()),
            "transport": "daemon", "cyber_access_program": self.program,
            "conversation": self.conversation, "context": self.context,
            "thread": self.thread_id, "turn": self.turn_id,
            "wait_id": self.wait_id, "delta_count": self.stream.count, "delta_bytes": self.stream.bytes,
            "input_kind": self.input_kind, "continued": self.continued,
            "replay_reason": self.replay_reason,
            "cache_parent": self.cache_parent,
            "prompt_bytes": self.prompt_bytes,
            "warm_wait_ms": self.warm_wait_ms,
            "warm_group": self.warm_group.map(|group| format!("{group:016x}")),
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
        if self.input_kind == "interrupt" && self.tokens.is_none() {
            return;
        }
        self.account_if(|| true);
        tracing::debug!(target: "sashiko::ai::usage", "codex_usage {}", self.record());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_trace() -> TurnTrace {
        let route = super::super::tests::route(None);
        let mut attempt = Attempt::new(&route, &Default::default());
        attempt.trace_messages = true;
        attempt.trace_stream = false;
        let trace = attempt.turn_trace("one", 1);
        assert!(trace.writer.is_some());
        trace
    }

    #[test]
    fn ignored_messages_do_not_schedule_blocking_work() {
        use futures_util::FutureExt;

        // A second dispatch keeps tracing's callsite filters per-subscriber.
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(io::sink)
                .finish(),
        );
        let mut trace = message_trace();
        // No runtime: submitting even a no-op to spawn_blocking would panic.
        for (method, label) in [
            ("item/reasoning/textDelta", "other"),
            ("item/started", "item/started"),
            ("item/completed", "item/completed"),
        ] {
            let event = json!({"method":method, "params":{"item":{"type":"reasoning"}}});
            let returned = trace
                .notification(label, event.clone(), None)
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(returned, event);
        }
        assert_eq!(trace.writer.unwrap().try_lock().unwrap().seq, 0);
    }

    #[test]
    fn discarded_spill_holds_its_reservation_until_blocking_cleanup() {
        static TOTAL: AtomicU64 = AtomicU64::new(0);
        let mut first = Reservation::new(&TOTAL);
        let mut second = Reservation::new(&TOTAL);
        first.reserve(3, 10).unwrap();
        second.reserve(2, 10).unwrap();
        assert!(second.reserve(1, 10).is_err());
        assert_eq!(TOTAL.load(Ordering::Relaxed), 5);
        let early = EarlyTrace {
            bytes: Vec::new(),
            spill: Some((tempfile::tempfile().unwrap(), first)),
        };
        // Keep the only blocking worker busy while the reader discards
        // the turn. Runtime teardown then waits for deferred cleanup.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, gate) = tokio::sync::oneshot::channel::<()>();
        let busy = runtime.spawn_blocking(move || gate.blocking_recv());
        runtime.block_on(async {
            drop(early);
            assert_eq!(TOTAL.load(Ordering::Relaxed), 5);
            drop(release);
            let _ = busy.await.unwrap();
        });
        drop(runtime);
        assert_eq!(TOTAL.load(Ordering::Relaxed), 2);
        drop(second);
        assert_eq!(TOTAL.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn spill_failure_preserves_payload_and_replay_failure_allows_live_trace() {
        static TOTAL: AtomicU64 = AtomicU64::new(0);
        let log = tempfile::NamedTempFile::new().unwrap();
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_env_filter("warn,sashiko::ai::codex_messages=trace")
                .with_writer(log.reopen().unwrap())
                .finish(),
        );
        let with_file = |file| {
            let trace = message_trace();
            let mut writer = trace.writer.as_ref().unwrap().try_lock().unwrap();
            writer.early.as_mut().unwrap().spill = Some((file, Reservation::new(&TOTAL)));
            drop(writer);
            trace
        };
        // A read-only file fails after the reservation succeeds.
        let mut trace = with_file(std::fs::File::open(log.path()).unwrap());
        let payload = "x".repeat(70000);
        let result = trace.tool_result(json!(4), payload.clone()).await.unwrap();
        assert_eq!(result, (json!(4), payload));
        assert!(trace.writer.is_none());
        assert_eq!(TOTAL.load(Ordering::Relaxed), 0);
        trace.acknowledge().await.unwrap();

        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&[0xff, b'\n']).unwrap();
        let mut trace = with_file(file);
        trace.acknowledge().await.unwrap();
        trace
            .tool_result(json!(5), "still live".into())
            .await
            .unwrap();
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("Unable to buffer early Codex trace"));
        assert!(text.contains("Unable to replay early Codex trace"));
        assert!(text.contains("still live"));
    }

    #[tokio::test]
    async fn cancellation_during_replay_stops_after_the_blocked_write() {
        use std::time::Duration;
        use tokio::time::timeout;

        let (writes, mut written) = tokio::sync::mpsc::unbounded_channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_env_filter("off,sashiko::ai::codex_messages=trace")
                .with_writer(move || {
                    writes.send(std::thread::current().id()).unwrap();
                    let _ = lock_unpoisoned(&gate).recv_timeout(Duration::from_secs(5));
                    io::sink()
                })
                .finish(),
        );
        let mut trace = message_trace();
        for _ in 0..2 {
            let message = json!({"method":"item/completed",
                "params":{"item":{"type":"agentMessage","text":"x".repeat(70000)}}});
            trace
                .notification("item/completed", message, None)
                .await
                .unwrap();
        }
        let limit = Duration::from_secs(3);
        tokio::select! {
            _ = trace.acknowledge() => panic!("unexpected end of replay"),
            writer = timeout(limit, written.recv()) => {
                assert_ne!(writer.unwrap().unwrap(), std::thread::current().id());
            }
        }
        // Dropping the replay future signals cancellation without waiting
        // for the writer. Its dispatch is the last owner of the sender.
        drop(guard);
        drop(release);
        assert_eq!(timeout(limit, written.recv()).await.unwrap(), None);
    }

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
        assert_eq!(attempt.record()["warm_wait_ms"], 0);
        assert!(attempt.record()["warm_group"].is_null());
        attempt.prefix = Prefix::new("private", &[]);
        attempt.warm_wait_ms = 123;
        attempt.warm_group = Some(0x1234);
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
        assert_eq!(record["warm_wait_ms"], 123);
        assert_eq!(record["warm_group"], "0000000000001234");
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
