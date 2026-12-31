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

//! Bridge one server tool request to one normal Sashiko session step.
//! Only the stage can execute a tool. The daemon waits for its result.

use std::collections::HashSet;

use super::{
    AiResponse, AiTool, Attempt, Client, Context, Continuation, Dispatch, Reply, Result, Slot,
    Thread, Turn, Value, bail, ensure, json, oneshot, timeout, watch,
};
use crate::ai::{AiMessage, AiRole, ToolCall};

pub(super) fn declarations(tools: &[AiTool]) -> Result<Value> {
    let mut names = HashSet::new();
    let mut specs = Vec::with_capacity(tools.len());
    for tool in tools {
        ensure!(
            !tool.name.is_empty() && names.insert(&tool.name),
            "invalid or duplicate Codex tool name"
        );
        ensure!(tool.parameters.is_object(), "invalid Codex tool schema");
        specs.push(json!({
            "type":"function", "name":tool.name, "description":tool.description,
            "inputSchema":tool.parameters, "outputSchema":null,
        }));
    }
    Ok(Value::Array(specs))
}

#[derive(Default)]
pub(super) struct Calls {
    calls: HashSet<String>,
    requests: HashSet<Value>,
}

pub(super) struct Call {
    pub(super) rpc: Value,
    call: ToolCall,
}

impl Call {
    pub(super) fn into_rpc(self) -> Value {
        self.rpc
    }
}

impl Calls {
    pub(super) fn parse(
        &mut self,
        mut event: Value,
        names: &[String],
        keep_arguments: bool,
    ) -> Result<Call> {
        let rpc = event["id"].take();
        let params = &mut event["params"];
        let name = params["tool"].as_str().context("missing Codex tool name")?;
        ensure!(
            params["namespace"].is_null() && names.iter().any(|n| n == name),
            "undeclared Codex tool"
        );
        let id = params["callId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .context("invalid Codex tool call ID")?;
        ensure!(
            rpc.is_i64()
                || rpc
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 256),
            "invalid Codex tool request ID"
        );
        ensure!(
            params["arguments"].is_object(),
            "invalid Codex tool arguments"
        );
        ensure!(
            self.calls.insert(id.to_owned()) && self.requests.insert(rpc.clone()),
            "repeated Codex tool requests"
        );
        let call = ToolCall {
            id: id.to_owned(),
            function_name: name.to_owned(),
            // Disabled calls are validated and traced, but only need an
            // RPC ID for their negative reply.
            arguments: if keep_arguments {
                params["arguments"].take()
            } else {
                Value::Null
            },
            thought_signature: None,
        };
        Ok(Call { rpc, call })
    }
}

pub(super) enum ToolResume {
    Reply(Box<Dispatch>, String),
    Interrupt(Box<Handoff>),
}

// Like Dispatch, the actor owns the permit through cleanup even if the
// caller's deadline expires before the interrupt acknowledgement.
pub(super) struct Handoff {
    pub reply: oneshot::Sender<Result<super::ParkedThread>>,
    pub attempt: Attempt,
    pub _admission: super::Admission,
}

pub(super) struct Pending {
    pub rpc: Value,
    pub resume: oneshot::Receiver<ToolResume>,
    pub failed: oneshot::Sender<Failure>,
}

/// The provider cache and session runner see a normal tool request. Dropping
/// this handle cancels the waiting turn, including on a cache hit or expiry.
pub(in crate::ai::codex_cli) struct Waiting {
    call_id: String,
    thread_id: Option<String>,
    turn_id: Option<String>,
    effort: Option<String>,
    program: Option<super::CyberTier>,
    resume: oneshot::Sender<ToolResume>,
    failure: oneshot::Receiver<Failure>,
}

pub(super) struct Failure {
    pub error: anyhow::Error,
    pub usage: super::turn::Usage,
    pub model: String,
    pub observed_effort: Option<String>,
    pub idle: Option<super::Continuation>,
    pub shutting_down: bool,
}

impl Call {
    pub(super) fn publish(self, slot: &mut Slot, stop: &watch::Receiver<bool>) -> Result<Pending> {
        let dispatch = slot.dispatch.as_mut().context("missing Codex dispatch")?;
        let (resume, rx) = oneshot::channel();
        let (failed, failure) = oneshot::channel();
        let waiting = Waiting {
            call_id: self.call.id.clone(),
            thread_id: dispatch.attempt.thread_id.clone(),
            turn_id: dispatch.attempt.turn_id.clone(),
            effort: dispatch.attempt.observed_effort.clone(),
            program: dispatch.attempt.program,
            resume,
            failure,
        };
        let response = AiResponse {
            content: None,
            thought: None,
            thought_signature: None,
            tool_calls: Some(vec![self.call]),
            usage: dispatch.attempt.tokens.map(|tokens| tokens.usage()),
            truncated: false,
        };
        // Buffered events can win the select while cancellation is pending.
        // Serialize the handoff with shutdown and let send decide whether
        // the caller is still listening, even if it just dropped the receiver.
        let stopping = stop.borrow();
        ensure!(!*stopping, "Codex turn cancelled during shutdown");
        let reply = dispatch.reply.take().context("missing Codex reply")?;
        // The receiver may start running the tool before this task even
        // finishes logging the attempt. Transfer the permit with the reply
        // so it is released before tool execution, or retained for interrupt
        // if the caller cancelled before accepting the handoff.
        let result = Ok((Some(Continuation::Tool(waiting)), Ok(response)));
        let sent =
            dispatch
                .attempt
                .account_if(|| match reply.send((result, dispatch.admission.take())) {
                    Ok(()) => true,
                    Err((_, admission)) => {
                        dispatch.admission = admission;
                        false
                    }
                });
        drop(stopping);
        ensure!(sent, "Codex turn cancelled");

        dispatch.attempt.outcome = "tool_call";
        slot.dispatch = None;
        Ok(Pending {
            rpc: self.rpc,
            resume: rx,
            failed,
        })
    }
}

impl Waiting {
    // A non-retrying error can already be awaiting its terminal event
    // when synthesis queues. Allow both cleanup windows plus time to
    // schedule the actor and classify the error between them.
    const HANDOFF_TIMEOUT: std::time::Duration = super::CLEANUP
        .saturating_mul(2)
        .saturating_add(super::CLEANUP_SLACK);

    pub(in crate::ai::codex_cli) fn result<'a>(
        &self,
        messages: &'a [AiMessage],
    ) -> Option<&'a str> {
        let [msg] = messages else { return None };
        if msg.role != AiRole::Tool
            || msg.tool_call_id.as_ref() != Some(&self.call_id)
            || msg.tool_calls.is_some()
            || msg.thought.is_some()
            || msg.thought_signature.is_some()
        {
            return None;
        }
        msg.content.as_deref()
    }

    pub(in crate::ai::codex_cli) fn synthesis_followup<'a>(
        &self,
        messages: &'a [AiMessage],
    ) -> Option<&'a [AiMessage]> {
        let [first, rest @ ..] = messages else {
            return None;
        };
        if rest.is_empty()
            || self.result(std::slice::from_ref(first)).is_none()
            || !rest.iter().all(|msg| {
                msg.role == AiRole::User
                    && msg.tool_calls.is_none()
                    && msg.tool_call_id.is_none()
                    && msg.thought.is_none()
                    && msg.thought_signature.is_none()
            })
        {
            return None;
        }
        Some(messages)
    }

    /// Do not replay a pending tool result when the old actor cannot
    /// confirm that its turn ended. It may still be running.
    pub(in crate::ai::codex_cli) async fn finish(
        self,
        attempt: &mut Attempt,
    ) -> Result<super::ParkedThread> {
        // Bound the wait for the actor itself, too. A stream of ready
        // frames can otherwise keep the interrupt queued indefinitely.
        // Dropping the failure receiver cancels a still-waiting actor.
        timeout(Self::HANDOFF_TIMEOUT, self.finish_inner(attempt))
            .await
            .context("Codex final turn interruption not confirmed before deadline")
            .and_then(|result| result)
            .map_err(Self::handoff_error)
            .inspect_err(|_| attempt.outcome = "error")
    }

    async fn finish_inner(self, attempt: &mut Attempt) -> Result<super::ParkedThread> {
        let (tx, rx) = oneshot::channel();
        let mut usage = attempt.interruption();
        usage.program = self.program;
        let handoff = Box::new(Handoff {
            reply: tx,
            attempt: usage,
            _admission: crate::ai::concurrency_limited_provider::retain_admission(),
        });
        if self.resume.send(ToolResume::Interrupt(handoff)).is_ok()
            && let Ok(result) = rx.await
        {
            return result;
        }

        // The actor can close its receiver before the interrupt or race
        // it with a terminal frame. Account for either case exactly once.
        attempt.thread_id = self.thread_id;
        attempt.turn_id = self.turn_id;
        let failure = self
            .failure
            .await
            .context("Codex tool turn stopped; cannot safely retry")?;
        // The new route never started. This is usage from the tool owner.
        attempt.model = failure.model;
        attempt.program = self.program;
        attempt.observed_effort = failure.observed_effort;
        failure.usage.apply(attempt);
        Err(failure.error)
    }

    fn handoff_error(error: anyhow::Error) -> anyhow::Error {
        // The pending result and synthesis question have not been submitted.
        // Surface the original terminal rejection, not a misleading error
        // about a missing thread on a subsequent attempt.
        match error.downcast::<super::super::RouteRejection>() {
            Ok(rejection) => super::RemoteAiError {
                class: super::AiErrorClass::Fatal,
                message: rejection.message,
                terminal_non_completion: true,
            }
            .into(),
            Err(error) => error,
        }
    }

    pub(in crate::ai::codex_cli) async fn resume(
        self,
        text: String,
        mut attempt: Attempt,
    ) -> Reply {
        // The turn can terminate before its actor accepts this dispatch.
        attempt.thread_id = self.thread_id;
        attempt.turn_id = self.turn_id;
        attempt.observed_effort = self.effort;
        attempt.program = self.program;
        let (dispatch, rx) = Dispatch::new(attempt);
        if let Err(ToolResume::Reply(mut dispatch, _)) = self
            .resume
            .send(ToolResume::Reply(Box::new(dispatch), text))
        {
            // The daemon stopped accepting results while the tool ran.
            // Wait for the turn's final classification, including cleanup.
            match self.failure.await {
                Ok(failure) => {
                    dispatch.attempt.observed_effort = failure.observed_effort;
                    failure.usage.apply(&mut dispatch.attempt);
                    if !failure.shutting_down {
                        dispatch.attempt.outcome = "error";
                    }
                    return Ok((failure.idle, Err(failure.error)));
                }
                Err(_) => {
                    dispatch.attempt.outcome = "error";
                    bail!("Codex tool turn stopped; cannot safely retry");
                }
            }
        }
        rx.await.context("Codex tool turn task stopped")?.0
    }
}

impl Client {
    async fn reply_with_output(&mut self, rpc: Value, text: String) -> Result<()> {
        let large = text.len() >= super::BLOCKING_JSON;
        let encode = move || {
            // Only the stage's single-field error envelope signals failure.
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Status {
                #[serde(rename = "error")]
                _error: String,
            }
            let failed =
                text.trim_start().starts_with('{') && serde_json::from_str::<Status>(&text).is_ok();
            let mut reply = json!({"id":rpc, "result":{
                "contentItems":[{"type":"inputText"}], "success":!failed
            }});
            reply["result"]["contentItems"][0]["text"] = Value::String(text);
            reply.to_string()
        };
        let encoded = if large {
            tokio::task::spawn_blocking(encode).await?
        } else {
            encode()
        };
        self.send_encoded(encoded).await
    }

    pub(super) async fn send_tool_result(&mut self, rpc: Value, text: String) -> Result<()> {
        timeout(super::SETUP, self.reply_with_output(rpc, text))
            .await
            .context("Codex tool reply timed out")?
    }
}

impl Thread {
    // Drain any ready daemon frame before delivering a tool result so a
    // buffered turn completion is not overtaken by a late tool reply; only
    // cancellation or the error deadline can interrupt decoding or tracing.
    async fn tool_wait_step(
        &mut self,
        turn: &mut Turn,
        resume: &mut oneshot::Receiver<ToolResume>,
    ) -> Result<Option<ToolResume>> {
        let payload = tokio::select! {
            biased;
            // wait_for_tool() already yielded on cooperative budget; poll
            // unconstrained so a socket refill cannot yield past a
            // kernel-buffered frame into resume when budget was 1.
            frame = tokio::task::unconstrained(self.client.read_frame()) => {
                let Some(payload) = frame? else {
                    return Ok(None);
                };
                payload
            }
            next = resume, if turn.deadline().is_none() => {
                return next.map(Some).context("Codex tool request abandoned");
            }
        };
        let (msg, _) = self
            .client
            .handle_payload(payload)
            .await?
            .context("Codex daemon requested client interaction")?;
        ensure!(
            msg.get("id").is_none() || msg["method"] == "item/tool/call",
            "unexpected Codex reply during tool execution"
        );
        turn.check_lifecycle(&msg, &self.id, false)?;
        let settings_change = super::observed_settings_change(&msg, &self.id);
        turn.receive(msg, &self.id, &self.model, &self.tools, None)
            .await?;
        if let Some(change) = settings_change {
            self.apply_settings_change(change, None);
        }
        Ok(None)
    }

    // Keep servicing control frames while the stage executes its tool.
    // Parallel requests can arrive before the first reply. Preserve wire
    // order, but never dispatch another call outside the session loop.
    pub(super) async fn wait_for_tool(
        &mut self,
        turn: &mut Turn,
        resume: &mut oneshot::Receiver<ToolResume>,
    ) -> Result<ToolResume> {
        loop {
            // Tungstenite can serve a burst without polling the socket. Yield
            // here rather than inside read_frame() so exhausting cooperative
            // budget cannot let resume overtake buffered daemon frames.
            tokio::task::consume_budget().await;
            // After a non-retrying error, keep reading until completion,
            // retry or cleanup. Don't send results or dispatch parallel
            // calls while the daemon is ending the turn.
            let deadline = turn.deadline();
            tokio::select! {
                biased;
                _ = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending().await,
                    }
                } => turn.on_timeout(deadline).await?,
                event = self.tool_wait_step(turn, resume) => {
                    if let Some(result) = event? {
                        return Ok(result);
                    }
                }
            }
            match turn.terminal() {
                Some(super::turn::Terminal::Completed) => {
                    bail!("Codex turn ended while awaiting a tool result");
                }
                Some(super::turn::Terminal::Failed { error, explicit }) => {
                    let tokens = turn.failed_usage(self).tokens();
                    // The daemon never accepted this tool result.
                    return Err(tokio::task::spawn_blocking(move || {
                        if explicit {
                            let mut err = super::turn_error(&error, tokens);
                            if let Some(rejection) =
                                err.downcast_mut::<super::super::RouteRejection>()
                            {
                                rejection.undelivered_tool = true;
                            }
                            err
                        } else {
                            super::remote_error(&error).into()
                        }
                    })
                    .await?);
                }
                Some(super::turn::Terminal::Interrupted(error)) => {
                    // The daemon never accepted this tool result.
                    return Err(
                        tokio::task::spawn_blocking(move || super::remote_error(&error))
                            .await?
                            .into(),
                    );
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn final_handoff_deadline_includes_wait_for_actor_and_failure() {
        for accepted in [true, false] {
            let route = crate::ai::codex_cli::tests::route(Some("medium"));
            let mut attempt = Attempt::new(&route, &Default::default());
            let (resume, mut actor) = oneshot::channel();
            let (tx, failure) = oneshot::channel();
            if !accepted {
                actor.close();
            }
            let waiting = Waiting {
                call_id: "call".into(),
                thread_id: None,
                turn_id: None,
                effort: None,
                program: None,
                resume,
                failure,
            };
            let start = tokio::time::Instant::now();
            let mut finish = Box::pin(waiting.finish(&mut attempt));
            assert!(futures_util::poll!(&mut finish).is_pending());
            tokio::time::advance(super::super::CLEANUP * 2).await;
            assert!(futures_util::poll!(&mut finish).is_pending());
            let error = finish.await.err().unwrap();
            assert!(error.to_string().contains("not confirmed before deadline"));
            assert_eq!(start.elapsed(), Waiting::HANDOFF_TIMEOUT);
            assert!(tx.is_closed());
            assert_eq!(attempt.outcome, "error");
        }
    }

    #[test]
    fn cancelled_tool_handoff_keeps_the_dispatch() {
        use crate::ai::codex_cli::usage::{RequestUsage, Tokens};

        let route = crate::ai::codex_cli::tests::route(Some("medium"));
        for shutdown in [false, true] {
            let charges = RequestUsage::new();
            let mut attempt = Attempt::new(&route, &Default::default());
            charges.track(&mut attempt);
            attempt.tokens = Tokens::parse(&json!({"inputTokens":100,"outputTokens":10}));
            let (dispatch, mut reply) = Dispatch::new(attempt);
            let mut slot = Slot {
                dispatch: Some(dispatch),
                failure: None,
                handoff: None,
            };
            let (sender, stop) = watch::channel(false);
            if shutdown {
                sender.send(true).unwrap();
            } else {
                reply.close();
            }
            let call = Call {
                rpc: json!(1),
                call: ToolCall {
                    id: "call".into(),
                    function_name: "tool".into(),
                    arguments: json!({}),
                    thought_signature: None,
                },
            };
            let error = call.publish(&mut slot, &stop).err().unwrap();
            assert!(
                error
                    .to_string()
                    .contains(if shutdown { "shutdown" } else { "cancelled" })
            );
            let mut dispatch = slot.dispatch.unwrap();
            assert_eq!(dispatch.attempt.outcome, "cancelled");
            assert!(slot.failure.is_none());
            assert!(reply.try_recv().is_err());
            // Cleanup can still see a newer cumulative total. Only that
            // snapshot belongs to the cancelled request.
            dispatch.attempt.tokens = Tokens::parse(&json!({"inputTokens":140,"outputTokens":15}));
            drop(dispatch);
            let mut response = serde_json::from_value(json!({})).unwrap();
            assert_eq!(charges.finish(&mut response).len(), 1);
            assert_eq!(response.usage.unwrap().total_tokens, 155);
        }
    }
}
