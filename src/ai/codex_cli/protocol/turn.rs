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

//! Fold notifications into the current session step even when no caller
//! owns an inference permit. Only calls need an ordered queue.

use std::collections::VecDeque;
use std::sync::Arc;

use super::super::usage::Stream;
use super::{
    Attempt, CLEANUP, Instant, Result, Tokens, Value, Wait, check_settings, daemon_wait, ensure,
    progress_timeout, refused, timeout, tools, wait_trace,
};

/// Check routing before retaining or tracing any payload. A tool request
/// cannot be ignored like a notification: the server expects a response.
pub(super) fn addressed<'a>(
    event: &'a Value,
    thread: &str,
    explicit: bool,
    model: &str,
    effort: Option<&str>,
) -> Result<Option<&'a str>> {
    let p = &event["params"];
    if event["method"] == "item/tool/call" {
        ensure!(
            event.get("id").is_some()
                && p["threadId"] == thread
                && p["turnId"].is_string()
                && p.get("turn").is_none(),
            "unexpected Codex tool request"
        );
    }
    if p["threadId"].is_null() || p["threadId"] == thread {
        check_settings(event, explicit, Some(model), effort)?;
    }
    if p["threadId"] != thread {
        return Ok(None);
    }
    if let (Some(a), Some(b)) = (p.get("turnId"), p["turn"].get("id")) {
        ensure!(a == b, "conflicting Codex turn IDs");
    }
    Ok(if event["method"] == "turn/completed" {
        p["turn"]["id"].as_str()
    } else {
        p["turnId"].as_str()
    })
}

// Each call ends a separately billed session step. Keep its counters,
// not the draft text or the individual progress updates that produced it.
struct Meter {
    wait: Wait,
    // Keep the highest coherent snapshot for billing even if the last
    // update cannot establish a reliable boundary for reuse.
    total: Option<Tokens>,
    fresh: bool,
    last: Option<Tokens>,
    stream: Stream,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            wait: daemon_wait("turn"),
            total: None,
            fresh: false,
            last: None,
            stream: Default::default(),
        }
    }
}

// A failed tool wait can end before the next attempt exists. Keep only
// its unreported counts, not the queued requests or the turn itself.
pub(super) struct Usage {
    tokens: Option<Tokens>,
    last_call: Option<Tokens>,
    unattributed: bool,
    stream: Stream,
}

impl Usage {
    pub(super) fn tokens(&self) -> Option<Tokens> {
        self.tokens
    }

    pub(super) fn apply(self, attempt: &mut Attempt) {
        attempt.tokens = self.tokens;
        attempt.last_call = self.last_call;
        attempt.unattributed = self.unattributed;
        attempt.stream = self.stream;
    }
}

// A repeated total can fill in missing details but cannot certify a new
// billing boundary. Reject malformed or regressing totals without losing
// the last coherent snapshot, including after an interrupt.
pub(super) fn update_usage(
    latest: &mut Option<Tokens>,
    last: &mut Option<Tokens>,
    usage: &Value,
) -> Option<Tokens> {
    let total = Tokens::parse(&usage["total"])?;
    let delta = total.since(*latest)?;
    if delta.has_progress() {
        *latest = Some(total);
        *last = Tokens::parse(&usage["last"]);
    } else if let Some(previous) = latest {
        previous.fill_missing(total);
        if let Some(detail) = Tokens::parse(&usage["last"]) {
            last.get_or_insert(detail).fill_missing(detail);
        }
    }
    Some(delta)
}

impl Meter {
    fn update(&mut self, usage: &Value) {
        match update_usage(&mut self.total, &mut self.last, usage) {
            Some(delta) if delta.has_progress() => self.fresh = true,
            Some(_) => {}
            None => self.fresh = false,
        }
    }

    fn usage(&self, thread: &super::Thread) -> Usage {
        let tokens = self
            .total
            .and_then(|n| n.since(thread.usage))
            .filter(|delta| delta.has_progress());
        Usage {
            tokens,
            last_call: tokens.and(self.last),
            unattributed: thread.usage_gap,
            stream: self.stream,
        }
    }
}

#[derive(Default)]
struct Progress {
    meter: Meter,
    messages: usize,
    answer: Option<String>,
    pending_delta: bool,
    error: Option<Arc<Value>>,
    deadline: Option<Instant>,
}

impl Progress {
    fn arm_cleanup(&mut self) {
        if self.error.is_some() {
            self.deadline
                .get_or_insert_with(|| Instant::now() + CLEANUP);
        }
    }
}

pub(super) enum Terminal {
    Completed,
    Failed { error: Value, explicit: bool },
    Interrupted(Value),
}

pub(super) struct Turn {
    pub(super) id: String,
    pub(super) allow_tools: bool,
    request_id: u64,
    explicit: bool,
    effort: Option<String>,
    acknowledged: bool,
    calls: tools::Calls,
    ready: VecDeque<(tools::Call, Meter)>,
    progress: Progress,
    // A policy notice is diagnostic only. It must not block calls or
    // start cleanup while the daemon can still complete the turn.
    notice: Option<Value>,
    terminal: Option<Terminal>,
    trace: super::super::usage::TurnTrace,
}

impl Turn {
    pub(super) fn new(id: &str, request_id: u64, attempt: &Attempt, allow_tools: bool) -> Self {
        Self {
            id: id.to_owned(),
            allow_tools,
            request_id,
            explicit: attempt.program.is_some(),
            effort: attempt.requested_effort.clone(),
            acknowledged: false,
            calls: tools::Calls::default(),
            ready: VecDeque::new(),
            progress: Progress::default(),
            notice: None,
            terminal: None,
            trace: attempt.turn_trace(id, request_id),
        }
    }

    pub(super) fn completed(&self) -> bool {
        self.terminal.is_some()
    }

    pub(super) fn has_terminal_error(&self) -> bool {
        matches!(
            &self.terminal,
            Some(Terminal::Failed { error, .. } | Terminal::Interrupted(error)) if !error.is_null()
        )
    }

    // No new input was delivered. Preserve backoff on the old turn, and
    // keep a confirmed terminal refusal non-retryable.
    pub(super) async fn cleanup_error(&mut self) -> Result<Option<super::RemoteAiError>> {
        match self.terminal() {
            Some(Terminal::Failed { error, .. } | Terminal::Interrupted(error))
                if !error.is_null() =>
            {
                Ok(Some(
                    tokio::task::spawn_blocking(move || super::remote_error(&error)).await?,
                ))
            }
            _ => Ok(None),
        }
    }

    pub(super) fn has_calls(&self) -> bool {
        !self.ready.is_empty()
    }

    // An error can overtake a queued call before turn/start is acknowledged.
    // Hold the queue until a retry clears the error or the turn ends.
    fn calls_blocked(&self) -> bool {
        self.progress.error.is_some() || self.completed()
    }

    fn meter(&self) -> &Meter {
        // A retry can still release the first call under its original wait ID.
        if self.completed() {
            return &self.progress.meter;
        }
        self.ready.front().map_or(&self.progress.meter, |(_, m)| m)
    }

    pub(super) fn wait(&self) -> Wait {
        let mut wait = self.meter().wait.clone();
        wait.request_id = Some(self.request_id);
        wait
    }

    pub(super) async fn receive(
        &mut self,
        event: Value,
        thread: &str,
        model: &str,
        names: &[String],
        live: Option<&mut Stream>,
    ) -> Result<bool> {
        if addressed(&event, thread, self.explicit, model, self.effort.as_deref())?
            != Some(self.id.as_str())
        {
            ensure!(
                event["method"] != "item/tool/call",
                "unexpected Codex tool request"
            );
            return Ok(false);
        }
        self.observe(event, names, live).await?;
        Ok(true)
    }

    fn record_status(&mut self, event: &mut Value) -> Result<&'static str> {
        // Do not publish a remote method name or an unrecognized payload.
        let label = match event["method"].as_str() {
            Some("item/tool/call") => "item/tool/call",
            Some("item/agentMessage/delta") => "item/agentMessage/delta",
            Some("item/started") => "item/started",
            Some("item/completed") => "item/completed",
            Some("thread/tokenUsage/updated") => "thread/tokenUsage/updated",
            Some("error") if event["params"]["willRetry"] == true => "retry",
            Some("error") => "error",
            Some("turn/completed") => "turn/completed",
            _ => "other",
        };
        // Cancellation can drop the trace write after consuming this
        // frame. Commit errors, retries, completion and usage first.
        let progress = &mut self.progress;
        let meter = &mut progress.meter;
        match label {
            "retry" => {
                meter.stream.retry();
                // A retry invalidates the boundary, not the known charges.
                meter.fresh = false;
                progress.messages = 0;
                progress.answer = None;
                progress.pending_delta = false;
                progress.error = None;
                progress.deadline = None;
                self.notice = None;
            }
            "error" => {
                let error = self.trace.take_error(&mut event["params"]);
                if refused(&error) {
                    self.notice = Some(error);
                    progress.error = None;
                    progress.deadline = None;
                } else {
                    self.notice = None;
                    progress.error = Some(Arc::new(error));
                }
            }
            "thread/tokenUsage/updated" => {
                meter.update(&event["params"]["tokenUsage"]);
            }
            "turn/completed" => {
                // The terminal event may duplicate every item in the turn.
                let turn = &mut event["params"]["turn"];
                // Some daemons only send the diagnostic on the preceding
                // error notification. A retry clears it before a new attempt.
                let mut error = |turn: &mut Value| {
                    if turn["error"].is_null() {
                        progress
                            .error
                            .take()
                            .map(Arc::unwrap_or_clone)
                            .or_else(|| self.notice.take())
                            .unwrap_or_default()
                    } else {
                        self.trace.take_error(turn)
                    }
                };
                self.terminal = Some(match turn["status"].as_str() {
                    Some("completed") => Terminal::Completed,
                    Some("failed") => Terminal::Failed {
                        explicit: !turn["error"].is_null(),
                        error: error(turn),
                    },
                    Some("interrupted") => Terminal::Interrupted(error(turn)),
                    _ => anyhow::bail!("invalid Codex turn status"),
                });
            }
            _ => {}
        }
        Ok(label)
    }

    pub(super) async fn observe(
        &mut self,
        mut event: Value,
        names: &[String],
        live: Option<&mut Stream>,
    ) -> Result<()> {
        let method = event["method"].as_str();
        if self.completed() {
            ensure!(
                method != Some("item/tool/call"),
                "unexpected Codex tool request"
            );
            return Ok(());
        }
        let label = self.record_status(&mut event)?;
        wait_trace::event(label);
        let progress = &mut self.progress;
        let meter = &mut progress.meter;
        let delta = if label == "item/agentMessage/delta"
            && let Some(text) = event["params"]["delta"].as_str()
        {
            meter.stream.delta(text);
            progress.pending_delta |= !text.is_empty();
            // A tick or cancellation can overtake the trace write. The
            // live attempt already includes any blocked calls from account().
            if let Some(stream) = live {
                stream.delta(text);
                stream.publish();
            }
            Some((meter.wait.id, progress.messages, meter.stream))
        } else {
            None
        };
        if self.acknowledged && label == "error" {
            progress.arm_cleanup();
        }
        // A tool may still be running without an idle timer. Bound the
        // writer itself, including a cleanup deadline set by this frame.
        let deadline = progress.deadline;
        let write = self.trace.notification(label, event, delta);
        let mut event = match timeout(progress_timeout(deadline), write).await {
            Ok(event) => event?,
            Err(_) => return self.on_timeout(deadline).await,
        };
        let item = &event["params"]["item"];
        match label {
            "item/tool/call" => {
                ensure!(
                    progress.error.is_none(),
                    "Codex requested a tool after an error"
                );
                let call = self.calls.parse(event, names, self.allow_tools)?;
                // Queue a snapshot for this dispatch but carry the cumulative
                // peak forward, even if a failure overtakes the queued call.
                // Only subsequent progress certifies the next boundary.
                let meter = std::mem::take(progress).meter;
                progress.meter.total = meter.total;
                progress.meter.last = meter.last;
                self.ready.push_back((call, meter));
            }
            "item/completed" if item["type"] == "agentMessage" => {
                let final_answer = item["phase"].is_null() || item["phase"] == "final_answer";
                progress.pending_delta = false;
                if let Value::String(text) = event["params"]["item"]["text"].take() {
                    progress.messages += 1;
                    if final_answer {
                        progress.answer = Some(text);
                    }
                } else if final_answer {
                    progress.answer = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    // Unlike token totals, stream counters start over at each tool call.
    // Only calls still in the queue have not yet been billed.
    pub(super) fn failed_stream(&self) -> Stream {
        let mut stream = self.progress.meter.stream;
        for (_, meter) in &self.ready {
            stream.accumulate(meter.stream);
        }
        stream
    }

    pub(super) fn latest_total(&self) -> Option<Tokens> {
        self.progress.meter.total
    }

    pub(super) fn has_final_usage(&self) -> bool {
        self.progress.meter.fresh
    }

    pub(super) fn failed_usage(&self, thread: &super::Thread) -> Usage {
        Usage {
            stream: self.failed_stream(),
            ..self.progress.meter.usage(thread)
        }
    }

    pub(super) fn account(&self, attempt: &mut Attempt, thread: &super::Thread) -> Option<Tokens> {
        let blocked = self.calls_blocked();
        let meter = if blocked {
            &self.progress.meter
        } else {
            self.meter()
        };
        meter.usage(thread).apply(attempt);
        if blocked {
            attempt.stream = self.failed_stream();
        }
        attempt.stream.publish();
        meter.total
    }

    pub(super) fn next_call(&mut self) -> Result<Option<tools::Call>> {
        if matches!(self.terminal, Some(Terminal::Completed)) && self.has_calls() {
            anyhow::bail!("unexpected Codex tool request");
        }
        if self.calls_blocked() {
            return Ok(None);
        }
        let Some((call, meter)) = self.ready.pop_front() else {
            return Ok(None);
        };
        if self.allow_tools {
            return Ok(Some(call));
        }
        // Disabled calls belong to the same stream as the next step.
        let target = self
            .ready
            .front_mut()
            .map_or(&mut self.progress.meter, |(_, next)| next);
        target.stream.accumulate(meter.stream);
        Ok(Some(call))
    }

    pub(super) fn interrupted_tools(&self, pending: Value) -> super::InterruptedTools {
        let mut tools = super::InterruptedTools {
            turn: self.id.clone(),
            requests: std::collections::HashSet::from([pending]),
            overflowed: self.ready.len() >= super::InterruptedTools::MAX_IDS,
        };
        // Issue the interrupt before dropping any queued tool arguments.
        // On overflow the socket will not be reused, so skip even the IDs.
        if !tools.overflowed {
            for (call, _) in &self.ready {
                tools.remember(call.rpc.clone());
            }
        }
        tools
    }

    pub(super) async fn account_queued(&mut self) {
        let meter = &mut self.progress.meter;
        while let Some((_, queued)) = self.ready.pop_back() {
            meter.stream.accumulate(queued.stream);
            tokio::task::consume_budget().await;
        }
    }

    // Ordinary cleanup can race a queued tool result or final request.
    // Keep the diagnostic as well as the last unreported usage, without
    // accepting calls or authorizing reuse of this discarded thread.
    pub(super) fn drain_discarded(&mut self, mut event: Value, thread: &str) {
        let p = &event["params"];
        if event.get("id").is_some() || p["threadId"] != thread {
            return;
        }
        if super::terminal_for(&event, thread, &self.id)
            || (p["turnId"] == self.id
                && p["turn"].get("id").is_none_or(|id| id == &self.id)
                && matches!(
                    event["method"].as_str(),
                    Some("thread/tokenUsage/updated" | "error")
                ))
        {
            // terminal_for already validated the completion status.
            let _ = self.record_status(&mut event);
        }
    }

    // A later idle probe cannot see a closure or another turn consumed
    // while a tool was running. Active status alone is normal until we
    // request interruption.
    pub(super) fn check_lifecycle(
        &self,
        event: &Value,
        thread: &str,
        stopping: bool,
    ) -> Result<()> {
        let params = &event["params"];
        let valid = match event["method"].as_str() {
            Some("thread/closed" | "thread/started") => {
                super::idle_notification(event, thread, None)
            }
            Some("thread/status/changed") => {
                super::idle_notification(event, thread, None)
                    || (!stopping
                        && params["threadId"] == thread
                        && params["status"]["type"] == "active")
            }
            Some("turn/started") if params["threadId"] == thread => {
                !stopping && params["turn"]["id"] == self.id
            }
            _ => true,
        };
        ensure!(valid, "Codex thread changed during tool execution");
        Ok(())
    }

    // Use the live turn's model and effort checks on both sides of the
    // interrupt acknowledgement. Retain only IDs for late resolutions.
    pub(super) fn drain_event(
        &mut self,
        mut event: Value,
        thread: &str,
        model: &str,
        names: &[String],
        tools: &mut super::InterruptedTools,
    ) -> Result<()> {
        let id = addressed(&event, thread, self.explicit, model, self.effort.as_deref())?;
        self.check_lifecycle(&event, thread, true)?;
        ensure!(
            id.is_none_or(|id| id == self.id),
            "unexpected Codex turn during interruption"
        );
        if event.get("id").is_some() {
            ensure!(
                !self.completed()
                    && event["method"] == "item/tool/call"
                    && id == Some(self.id.as_str()),
                "unexpected Codex request during interruption"
            );
            if !tools.overflowed {
                tools.remember(self.calls.parse(event, names, false)?.into_rpc());
            }
        } else if id == Some(self.id.as_str())
            && (!self.completed() || event["method"] == "thread/tokenUsage/updated")
        {
            self.record_status(&mut event)?;
        }
        Ok(())
    }

    // Keep both the writer lock and the blocking write under the turn's
    // deadline before collect starts its own timer.
    pub(super) async fn trace_step(
        &mut self,
        result: Option<(Value, String)>,
    ) -> Result<Option<(Value, String)>> {
        // Before turn/start replies, SETUP bounds all candidate turns.
        // Only the selected turn can start its cleanup clock.
        if result.is_none() {
            self.acknowledged = true;
            self.progress.arm_cleanup();
        }
        let deadline = self.deadline();
        let write = async {
            match result {
                Some((rpc, text)) => self.trace.tool_result(rpc, text).await.map(Some),
                None => self.trace.acknowledge().await.map(|()| None),
            }
        };
        match timeout(progress_timeout(deadline), write).await {
            Ok(result) => Ok(result?),
            Err(_) => {
                self.on_timeout(deadline).await?;
                Ok(None)
            }
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.progress.deadline
    }

    pub(super) async fn on_timeout(&mut self, deadline: Option<Instant>) -> Result<()> {
        // A retry can clear a cleanup deadline during a trace write.
        // Conversely, a received error takes precedence over an idle timer.
        if self.completed() || (deadline.is_some() && self.deadline().is_none()) {
            return Ok(());
        }
        // An outer read timer can cancel the trace timer during error
        // classification. Keep the original until the turn is resolved.
        if let Some(error) = &self.progress.error {
            let error = Arc::clone(error);
            return Err(
                tokio::task::spawn_blocking(move || super::remote_error(&error))
                    .await?
                    .into(),
            );
        }
        Err(super::transient(
            "Codex turn timed out waiting for progress",
        ))
    }

    pub(super) fn terminal(&mut self) -> Option<Terminal> {
        // Keep the completion marker for the cancellation path.
        self.terminal
            .as_mut()
            .map(|end| std::mem::replace(end, Terminal::Completed))
    }

    pub(super) fn answer(&mut self) -> Result<Option<String>> {
        ensure!(
            !self.progress.pending_delta,
            "Codex turn ended with unfinished assistant text"
        );
        Ok(self.progress.answer.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_totals_fill_missing_details_without_certifying_progress() {
        let mut meter = Meter::default();
        meter.update(&json!({"total":{"inputTokens":100,"outputTokens":10}}));
        let detail = json!({"inputTokens":100,"outputTokens":10,
            "cachedInputTokens":80,"reasoningOutputTokens":5});
        meter.update(&json!({"total":detail,"last":detail}));
        assert!(meter.fresh);
        let baseline = meter.total.unwrap();
        assert_eq!(baseline.usage().cached_tokens, Some(80));
        assert_eq!(meter.last.unwrap().usage().reasoning_tokens, Some(5));

        meter.fresh = false;
        meter.update(
            &json!({"total":{"inputTokens":100,"outputTokens":10,"cachedInputTokens":7},
            "last":{"inputTokens":1,"outputTokens":1}}),
        );
        assert!(!meter.fresh);
        assert_eq!(meter.last.unwrap().usage().prompt_tokens, 100);
        let next = Tokens::parse(&json!({"inputTokens":120,"outputTokens":15,
            "cachedInputTokens":90,"reasoningOutputTokens":7}))
        .unwrap();
        let delta = next.since(meter.total).unwrap().usage();
        assert_eq!(delta.cached_tokens, Some(10));
        assert_eq!(delta.reasoning_tokens, Some(2));
    }

    #[tokio::test]
    async fn interrupt_collects_ids_without_dropping_the_tool_backlog() {
        let route = crate::ai::codex_cli::tests::route(Some("medium"));
        let attempt = Attempt::new(&route, &Default::default());
        let mut turn = Turn::new("one", 1, &attempt, true);
        let names = ["lookup".to_owned()];
        for id in 1..=super::super::InterruptedTools::MAX_IDS {
            let event = json!({"method":"item/tool/call","id":id,"params":{
                "tool":"lookup","callId":id.to_string(),"arguments":{}
            }});
            turn.observe(event, &names, None).await.unwrap();
        }
        let tools = turn.interrupted_tools(json!(0));
        assert!(tools.overflowed);
        assert_eq!(tools.requests.len(), 1);
        assert_eq!(turn.ready.len(), super::super::InterruptedTools::MAX_IDS);
        tokio::spawn(async move {
            // Exhaust the task's cooperative budget before finishing.
            let mut cleanup = Box::pin(turn.account_queued());
            assert!(futures_util::poll!(&mut cleanup).is_pending());
            cleanup.await;
            assert!(!turn.has_calls());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_tool_does_not_clear_a_turn_notice_but_a_retry_does() {
        let route = crate::ai::codex_cli::tests::route(Some("medium"));
        let attempt = Attempt::new(&route, &Default::default());
        let names = ["lookup".to_owned()];
        for retry in [false, true] {
            let mut turn = Turn::new("one", 1, &attempt, true);
            let notice = json!({"method":"error","params":{"willRetry":false,
                "error":{"codexErrorInfo":"cyberPolicy","message":"terminal notice"}}});
            turn.observe(notice, &names, None).await.unwrap();
            let call = json!({"method":"item/tool/call","id":1,"params":{
                "tool":"lookup","callId":"one","arguments":{}
            }});
            turn.observe(call, &names, None).await.unwrap();
            if retry {
                let event = json!({"method":"error","params":{"willRetry":true}});
                turn.observe(event, &names, None).await.unwrap();
            }
            let end = json!({"method":"turn/completed","params":{
                "turn":{"id":"one","status":"interrupted"}
            }});
            turn.observe(end, &names, None).await.unwrap();
            assert_eq!(turn.has_terminal_error(), !retry);
        }
    }

    #[tokio::test]
    async fn cleanup_starts_only_for_the_acknowledged_turn() {
        let route = crate::ai::codex_cli::tests::route(Some("medium"));
        let attempt = Attempt::new(&route, &Default::default());
        let error = json!({"method":"error","params":{"error":{"code":503},"willRetry":false}});
        let retry = json!({"method":"error","params":{"willRetry":true}});
        let mut turn = Turn::new("one", 1, &attempt, true);
        turn.observe(error.clone(), &[], None).await.unwrap();
        assert!(turn.deadline().is_none());
        turn.observe(retry.clone(), &[], None).await.unwrap();
        turn.trace_step(None).await.unwrap();
        assert!(turn.deadline().is_none());

        let mut turn = Turn::new("two", 1, &attempt, true);
        turn.observe(error.clone(), &[], None).await.unwrap();
        assert!(turn.deadline().is_none());
        turn.trace_step(None).await.unwrap();
        assert!(turn.deadline().is_some());
        turn.observe(retry, &[], None).await.unwrap();
        assert!(turn.deadline().is_none());
        turn.observe(error, &[], None).await.unwrap();
        assert!(turn.deadline().is_some());
    }
}
