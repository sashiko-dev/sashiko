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

use super::{
    Attempt, CLEANUP, Instant, Result, Tokens, Value, check_settings, ensure, refused, tools,
    wait_trace,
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
#[derive(Default)]
struct Meter {
    total: Option<Tokens>,
    last: Option<Tokens>,
}

// A failed tool wait can end before the next attempt exists. Keep only
// its unreported counts, not the queued requests or the turn itself.
pub(super) struct Usage {
    tokens: Option<Tokens>,
    last_call: Option<Tokens>,
    unattributed: bool,
}

impl Usage {
    pub(super) fn apply(self, attempt: &mut Attempt) {
        attempt.tokens = self.tokens;
        attempt.last_call = self.last_call;
        attempt.unattributed = self.unattributed;
    }
}

impl Meter {
    fn usage(&self, thread: &super::Thread) -> Usage {
        Usage {
            tokens: self.total.and_then(|n| n.since(thread.usage)),
            last_call: self.last,
            unattributed: thread.usage_gap,
        }
    }
}

#[derive(Default)]
struct Progress {
    meter: Meter,
    answer: Option<String>,
    pending_delta: bool,
    error: Option<Value>,
    deadline: Option<Instant>,
}

pub(super) enum Terminal {
    Completed,
    Failed { error: Value, explicit: bool },
    Interrupted(Value),
}

pub(super) struct Turn {
    id: String,
    pub(super) request_id: u64,
    explicit: bool,
    effort: Option<String>,
    calls: tools::Calls,
    ready: VecDeque<(tools::Call, Meter)>,
    progress: Progress,
    // A policy notice is diagnostic only. It must not block calls or
    // start cleanup while the daemon can still complete the turn.
    notice: Option<Value>,
    terminal: Option<Terminal>,
}

impl Turn {
    pub(super) fn new(id: &str, request_id: u64, attempt: &Attempt) -> Self {
        Self {
            id: id.to_owned(),
            request_id,
            explicit: attempt.program.is_some(),
            effort: attempt.requested_effort.clone(),
            calls: tools::Calls::default(),
            ready: VecDeque::new(),
            progress: Progress::default(),
            notice: None,
            terminal: None,
        }
    }

    pub(super) fn completed(&self) -> bool {
        self.terminal.is_some()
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
        self.ready.front().map_or(&self.progress.meter, |(_, m)| m)
    }

    pub(super) fn receive(
        &mut self,
        event: Value,
        thread: &str,
        model: &str,
        names: &[String],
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
        self.observe(event, names)?;
        Ok(true)
    }

    pub(super) fn observe(&mut self, mut event: Value, names: &[String]) -> Result<()> {
        let params = &event["params"];
        let item = &params["item"];
        let method = event["method"].as_str();
        if self.completed() {
            ensure!(
                method != Some("item/tool/call"),
                "unexpected Codex tool request"
            );
            return Ok(());
        }
        let progress = &mut self.progress;
        let meter = &mut progress.meter;
        // Do not publish a remote method name or an unrecognized payload.
        let label = match method {
            Some("item/tool/call") => "item/tool/call",
            Some("item/agentMessage/delta") => "item/agentMessage/delta",
            Some("item/started") => "item/started",
            Some("item/completed") => "item/completed",
            Some("thread/tokenUsage/updated") => "thread/tokenUsage/updated",
            Some("error") if params["willRetry"] == true => "retry",
            Some("error") => "error",
            Some("turn/completed") => "turn/completed",
            _ => "other",
        };
        wait_trace::event(label);
        match method {
            Some("item/tool/call") => {
                ensure!(
                    progress.error.is_none(),
                    "Codex requested a tool after an error"
                );
                let call = self.calls.parse(event, names)?;
                self.ready.push_back((call, std::mem::take(progress).meter));
            }
            Some("item/agentMessage/delta") => {
                if let Some(delta) = params["delta"].as_str() {
                    progress.pending_delta |= !delta.is_empty();
                }
            }
            Some("item/completed") if item["type"] == "agentMessage" => {
                let final_answer = item["phase"].is_null() || item["phase"] == "final_answer";
                progress.pending_delta = false;
                if let Value::String(text) = event["params"]["item"]["text"].take() {
                    if final_answer {
                        progress.answer = Some(text);
                    }
                } else if final_answer {
                    progress.answer = None;
                }
            }
            Some("thread/tokenUsage/updated") => {
                meter.total = Tokens::parse(&params["tokenUsage"]["total"]);
                meter.last = Tokens::parse(&params["tokenUsage"]["last"]);
            }
            Some("error") if params["willRetry"] == true => {
                meter.total = None;
                meter.last = None;
                progress.answer = None;
                progress.pending_delta = false;
                progress.error = None;
                progress.deadline = None;
                self.notice = None;
            }
            Some("error") => {
                let error = event["params"]["error"].take();
                if refused(&error) {
                    self.notice = Some(error);
                    progress.error = None;
                    progress.deadline = None;
                } else {
                    self.notice = None;
                    progress.error = Some(error);
                    progress
                        .deadline
                        .get_or_insert_with(|| Instant::now() + CLEANUP);
                }
            }
            Some("turn/completed") => {
                // The terminal event may duplicate every item in the turn.
                let turn = &mut event["params"]["turn"];
                // Some daemons only send the diagnostic on the preceding
                // error notification. A retry clears it before a new attempt.
                let mut error = |turn: &mut Value| {
                    if turn["error"].is_null() {
                        progress
                            .error
                            .take()
                            .or_else(|| self.notice.take())
                            .unwrap_or_default()
                    } else {
                        turn["error"].take()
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
        Ok(())
    }

    // A skipped parallel call may hold the latest cumulative update.
    fn latest_meter(&self) -> &Meter {
        let meter = &self.progress.meter;
        if meter.total.is_none()
            && let Some((_, latest)) = self.ready.iter().rfind(|(_, m)| m.total.is_some())
        {
            return latest;
        }
        meter
    }

    pub(super) fn failed_usage(&self, thread: &super::Thread) -> Usage {
        self.latest_meter().usage(thread)
    }

    pub(super) fn account(&self, attempt: &mut Attempt, thread: &super::Thread) -> Option<Tokens> {
        let meter = if self.calls_blocked() {
            self.latest_meter()
        } else {
            self.meter()
        };
        meter.usage(thread).apply(attempt);
        meter.total
    }

    pub(super) fn next_call(&mut self) -> Result<Option<tools::Call>> {
        if matches!(self.terminal, Some(Terminal::Completed)) && self.has_calls() {
            anyhow::bail!("unexpected Codex tool request");
        }
        if self.calls_blocked() {
            return Ok(None);
        }
        Ok(self.ready.pop_front().map(|(call, _)| call))
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.progress.deadline
    }

    pub(super) async fn timed_out<T>(&mut self) -> Result<T> {
        if let Some(error) = self.progress.error.take() {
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
