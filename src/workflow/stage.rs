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

//! Declarative stage definitions and executable stage implementations.

use anyhow::Result;
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::time::Instant;

use crate::ai::{
    AiMessage, AiProvider, AiResponse, AiResponseFormat, AiTool, ErrorAction, LlmSession,
    ReasoningEffort, SessionRunner, ToolCall, ValidationError,
};
use crate::toolbox::ToolBox;
use crate::toolbox::command::TOOL_COMMAND_TIMEOUT;
use crate::toolbox::swarm_board::SwarmBoard;

use super::events::WorkflowEvent;
use super::output::OutputFormat;
use super::policy::{RecitationPolicy, StagePolicy, ToolScope};
use super::prompt::PromptTemplate;

/// Outcome and metrics from executing a single stage.
#[derive(Debug, Clone, Default)]
pub struct StageOutcome {
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub tokens_cached: u32,
    pub history: Vec<AiMessage>,
    pub skipped: bool,
    /// Why the stage failed.
    pub error: Option<String>,
}

impl StageOutcome {
    /// Returns true if the stage was skipped via `skip_if` without invoking the model.
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// Returns the number of assistant turns recorded in this stage's conversation history.
    pub fn turns(&self) -> usize {
        self.history
            .iter()
            .filter(|m| m.role == crate::ai::AiRole::Assistant)
            .count()
    }
}

/// Execution environment provided to stages during workflow runs.
pub struct WorkflowEnv<'a> {
    pub provider: Arc<dyn AiProvider>,
    pub tools: Arc<ToolBox>,
    pub base_dir: &'a std::path::Path,
    pub context_tag: Option<String>,
}

/// A deferred state mutation function returned after isolated stage execution.
pub type StateMutation<S> = Box<dyn FnOnce(&mut S) + Send>;

/// A type-erased executable stage that operates on workflow state `S`.
#[async_trait]
pub trait ExecutableStage<S: Send + Sync>: Send + Sync {
    /// Returns the human-readable name of the stage.
    fn name(&self) -> &'static str;

    /// Whether a failure of this stage must abort its parallel batch even
    /// under `ParallelPolicy::BestEffort`.
    fn is_required(&self) -> bool {
        false
    }

    /// Executes the stage in isolation against immutable state `&S`, returning
    /// execution metrics and a deferred reducer mutation to apply to `&mut S`.
    async fn execute_isolated(
        &self,
        env: &WorkflowEnv<'_>,
        state: &S,
        event_cb: Option<&(dyn Fn(WorkflowEvent) + Send + Sync)>,
    ) -> Result<(StageOutcome, StateMutation<S>)>;

    /// Executes the stage and immediately applies its mutation to `&mut S`.
    async fn execute(
        &self,
        env: &WorkflowEnv<'_>,
        state: &mut S,
        event_cb: Option<&(dyn Fn(WorkflowEvent) + Send + Sync)>,
    ) -> Result<StageOutcome> {
        let (outcome, mutation) = self.execute_isolated(env, state, event_cb).await?;
        mutation(state);
        Ok(outcome)
    }
}

/// Reducer function applying stage output `T` to mutable workflow state `S`.
pub type StageReducer<S, T> = Arc<dyn Fn(&mut S, T) + Send + Sync>;

/// Conditional predicate determining whether a stage should be evaluated.
pub type StageCondition<S> = Arc<dyn Fn(&S) -> bool + Send + Sync>;

/// Dynamic resolver attaching a per-review swarm board from workflow state.
pub type SwarmBoardResolver<S> = Arc<dyn Fn(&S) -> Option<Arc<SwarmBoard>> + Send + Sync>;

/// A declarative workflow stage with typed output `T` and state reduction.
pub struct Stage<S, T> {
    pub name: &'static str,
    pub system_prompt: Option<PromptTemplate<S>>,
    pub user_prompt: PromptTemplate<S>,
    pub output_format: OutputFormat<S, T>,
    pub policy: StagePolicy,
    pub reducer: StageReducer<S, T>,
    pub skip_if: Option<StageCondition<S>>,
    /// A required stage aborts its parallel batch on failure even under
    /// `ParallelPolicy::BestEffort`, so its output is never silently lost.
    pub required: bool,
    /// Optional per-review shared swarm message board for exploratory stages.
    pub swarm_board: Option<Arc<SwarmBoard>>,
    /// Optional state-based resolver for attaching a per-review swarm board
    /// when a stage is constructed before the review state exists.
    pub swarm_board_fn: Option<SwarmBoardResolver<S>>,
}

impl<S: 'static, T: 'static> Stage<S, T> {
    /// Creates a builder for a stage with a given name.
    pub fn builder(name: &'static str) -> StageBuilder<S, T> {
        StageBuilder::new(name)
    }
}

/// Builder for constructing [`Stage`] instances.
pub struct StageBuilder<S, T> {
    name: &'static str,
    system_prompt: Option<PromptTemplate<S>>,
    user_prompt: Option<PromptTemplate<S>>,
    output_format: Option<OutputFormat<S, T>>,
    policy: StagePolicy,
    reducer: Option<StageReducer<S, T>>,
    skip_if: Option<StageCondition<S>>,
    required: bool,
    swarm_board: Option<Arc<SwarmBoard>>,
    swarm_board_fn: Option<SwarmBoardResolver<S>>,
}

impl<S: 'static, T: 'static> StageBuilder<S, T> {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            system_prompt: None,
            user_prompt: None,
            output_format: None,
            policy: StagePolicy::default(),
            reducer: None,
            skip_if: None,
            required: false,
            swarm_board: None,
            swarm_board_fn: None,
        }
    }

    /// Sets the system prompt template.
    pub fn system_prompt(mut self, template: PromptTemplate<S>) -> Self {
        self.system_prompt = Some(template);
        self
    }

    /// Sets the user prompt template.
    pub fn user_prompt(mut self, template: PromptTemplate<S>) -> Self {
        self.user_prompt = Some(template);
        self
    }

    /// Sets the expected output format.
    pub fn output_format(mut self, fmt: OutputFormat<S, T>) -> Self {
        self.output_format = Some(fmt);
        self
    }

    /// Sets the stage execution policy.
    pub fn policy(mut self, policy: StagePolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Configures the tool availability scope for this stage.
    pub fn tools(mut self, scope: ToolScope) -> Self {
        self.policy.tools = scope;
        self
    }

    /// Sets sampling temperature.
    pub fn temperature(mut self, temp: f32) -> Self {
        self.policy.temperature = temp;
        self
    }

    /// Sets max conversational turns.
    pub fn max_turns(mut self, turns: usize) -> Self {
        self.policy.max_turns = turns;
        self
    }

    /// Configures the recitation error policy.
    pub fn on_recitation(mut self, policy: RecitationPolicy) -> Self {
        self.policy.recitation_policy = policy;
        self
    }

    /// Sets the reasoning effort override for this stage.
    pub fn reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.policy.reasoning_effort = Some(effort);
        self
    }

    /// Defines how the stage output `T` mutates the workflow state `&mut S`.
    pub fn reduce<F>(mut self, reducer: F) -> Self
    where
        F: Fn(&mut S, T) + Send + Sync + 'static,
    {
        self.reducer = Some(Arc::new(reducer));
        self
    }

    /// Skips execution of this stage if the predicate returns true.
    pub fn skip_if<F>(mut self, predicate: F) -> Self
    where
        F: Fn(&S) -> bool + Send + Sync + 'static,
    {
        self.skip_if = Some(Arc::new(predicate));
        self
    }

    /// Marks the stage as required: its failure aborts the enclosing parallel
    /// batch regardless of the batch's `ParallelPolicy`.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Attaches a per-review shared swarm message board to this stage.
    pub fn swarm_board(mut self, board: Arc<SwarmBoard>) -> Self {
        self.swarm_board = Some(board);
        self
    }

    /// Resolves a per-review shared swarm message board from workflow state at execution time.
    pub fn swarm_board_from_state<F>(mut self, resolver: F) -> Self
    where
        F: Fn(&S) -> Option<Arc<SwarmBoard>> + Send + Sync + 'static,
    {
        self.swarm_board_fn = Some(Arc::new(resolver));
        self
    }

    /// Builds the stage.
    pub fn build(self) -> Stage<S, T> {
        let user_prompt = self
            .user_prompt
            .expect("user_prompt must be configured for stage");
        let output_format = self
            .output_format
            .expect("output_format must be configured for stage");
        let reducer = self.reducer.unwrap_or_else(|| Arc::new(|_, _| {}));

        Stage {
            name: self.name,
            system_prompt: self.system_prompt,
            user_prompt,
            output_format,
            policy: self.policy,
            reducer,
            skip_if: self.skip_if,
            required: self.required,
            swarm_board: self.swarm_board,
            swarm_board_fn: self.swarm_board_fn,
        }
    }
}

struct LastToolCall {
    name: String,
    args: Value,
    // A repeated board post acknowledges the existing claim or release.
    // Failed posts have no sequence number and can be retried.
    post_seq: Option<u64>,
}

const REPEAT_WARNING: &str = "Repeated tool call with identical arguments. Retry only if needed.";

fn tool_reply(mut result: Value, warn: bool) -> Value {
    if !warn {
        return result;
    }
    // Annotate only this reply, never the toolbox's cached value. Keep the
    // error field visible and large plain-text outputs free of JSON escaping.
    match &mut result {
        Value::String(text) => {
            text.push_str("\n\n[Sashiko: ");
            text.push_str(REPEAT_WARNING);
            text.push(']');
        }
        Value::Object(fields) if !fields.contains_key("sashiko_warning") => {
            fields.insert("sashiko_warning".into(), REPEAT_WARNING.into());
        }
        _ => return json!({ "output": result, "sashiko_warning": REPEAT_WARNING }),
    }
    result
}

/// Dynamic adapter bridging [`Stage`] to [`LlmSession`].
struct StageSession<'a, S, T> {
    stage: &'a Stage<S, T>,
    state: &'a S,
    tools: Arc<ToolBox>,
    swarm_board: Option<Arc<SwarmBoard>>,
    system_prompt: String,
    user_prompt: String,
    log_user_prompt: String,
    context_tag: Option<String>,
    recitation_fallback_active: bool,
    last_tool_call: Option<LastToolCall>,
}

impl<S, T> StageSession<'_, S, T> {
    async fn dispatch(
        &self,
        last: &mut Option<LastToolCall>,
        name: &str,
        args: Value,
        retry_deadline: Option<Instant>,
    ) -> (Value, bool) {
        let normalized = name.trim().to_lowercase();
        let (current, repeated) = match last {
            Some(prev) if prev.name == name && prev.args == args => (prev, true),
            _ => (
                last.insert(LastToolCall {
                    name: name.to_owned(),
                    args: args.clone(),
                    post_seq: None,
                }),
                false,
            ),
        };
        let board_allowed = match &self.stage.policy.tools {
            ToolScope::None => false,
            ToolScope::All => true,
            ToolScope::Selected(names) => names.contains(&normalized),
        };
        let result = if board_allowed
            && let Some(board) = self.swarm_board.as_deref()
            && SwarmBoard::is_board_tool(&normalized)
        {
            board.call_tool_for_run(self.stage.name, &normalized, args, &mut current.post_seq)
        } else {
            self.tools
                .call_with_deadline(name, args, retry_deadline)
                .await
        };
        let reply = result.unwrap_or_else(|e| json!({ "error": e.to_string() }));
        let warn = repeated
            && normalized != "local_exec"
            && !SwarmBoard::is_repeatable_board_tool(&normalized);
        if warn {
            tracing::warn!(stage = self.stage.name, tool = name, "Repeated tool call");
        }
        (reply, warn)
    }
}

#[async_trait]
impl<'a, S: Send + Sync + 'static, T: DeserializeOwned + Send + 'static> LlmSession
    for StageSession<'a, S, T>
{
    type Output = T;

    fn system_prompt(&self) -> String {
        self.system_prompt.clone()
    }

    fn initial_user_prompt(&self) -> String {
        self.user_prompt.clone()
    }

    fn log_user_prompt(&self) -> String {
        self.log_user_prompt.clone()
    }

    fn format_validation_feedback(&self, violation: &str) -> String {
        self.stage.output_format.format_feedback(violation)
    }

    fn tools(&self) -> Option<Vec<AiTool>> {
        let mut decls = match &self.stage.policy.tools {
            ToolScope::None => return None,
            ToolScope::All => self.tools.get_declarations_generic(),
            ToolScope::Selected(names) => self
                .tools
                .get_declarations_generic()
                .into_iter()
                .filter(|t| names.contains(&t.name))
                .collect(),
        };
        if self.swarm_board.is_some() {
            let board_decls = SwarmBoard::tool_declarations();
            match &self.stage.policy.tools {
                ToolScope::All => decls.extend(board_decls),
                ToolScope::Selected(names) => {
                    decls.extend(board_decls.into_iter().filter(|t| names.contains(&t.name)));
                }
                ToolScope::None => {}
            }
            decls.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Some(decls)
    }

    fn temperature(&self) -> Option<f32> {
        Some(self.stage.policy.temperature)
    }

    fn context_tag(&self) -> Option<String> {
        self.context_tag.clone()
    }

    fn response_format(&self) -> Option<AiResponseFormat> {
        if self.recitation_fallback_active {
            return None;
        }
        self.stage
            .output_format
            .schema()
            .map(|s| AiResponseFormat::Json {
                schema: Some(s.clone()),
            })
    }

    fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.stage.policy.reasoning_effort
    }

    async fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        let mut last = self.last_tool_call.take();
        let (reply, warn) = self.dispatch(&mut last, name, args, None).await;
        self.last_tool_call = last;
        Ok(tool_reply(reply, warn))
    }

    async fn call_tools(&mut self, mut calls: Vec<ToolCall>) -> Result<Vec<(String, Value)>> {
        let mut results = Vec::with_capacity(calls.len());
        if calls.is_empty() {
            return Ok(results);
        }

        // Serialize adjacent identical requests so a cold cache doesn't
        // launch duplicate processes. Distinct runs can proceed in parallel.
        let mut previous = self.last_tool_call.take();
        let session = &*self;
        let runs = calls
            .chunk_by_mut(|a, b| {
                // Builds must queue independently on the toolbox mutex in
                // request order, even for a sequence like build A, A, B.
                a.function_name == b.function_name && a.arguments == b.arguments
                    && !a.function_name.trim().eq_ignore_ascii_case("local_exec")
            })
            .map(|run| {
                // Only the first run can continue the previous turn's last call.
                let mut last = previous.take();
                async move {
                    let mut replies: Vec<(String, Value, bool)> = Vec::with_capacity(run.len());
                    let mut full = 0;
                    // Each turn gets a normal first attempt. Do not multiply
                    // a command timeout by the number of same-batch retries.
                    let deadline = Instant::now() + TOOL_COMMAND_TIMEOUT;
                    for (index, call) in run.iter_mut().enumerate() {
                        let (mut reply, warn) = session
                            .dispatch(
                                &mut last,
                                &call.function_name,
                                call.arguments.take(),
                                (index > 0).then_some(deadline),
                            )
                            .await;
                        // Compare actual replies before adding warnings. Avoid
                        // copying identical output into history for every ID.
                        // Keep errors and board receipts explicit.
                        if warn && reply.get("error").is_none()
                            && last.as_ref().is_some_and(|req| req.post_seq.is_none())
                            && replies.get(full).is_some_and(|(_, prev, _)| prev == &reply)
                        {
                            reply = json!({"output": "Same result as the preceding call in this batch."});
                        } else {
                            full = index;
                        }
                        replies.push((std::mem::take(&mut call.id), reply, warn));
                    }
                    (last, replies)
                }
            });
        // join_all yields runs in request order, even if a later one finished first.
        for (last, replies) in futures_util::future::join_all(runs).await {
            self.last_tool_call = last;
            results.extend(
                replies
                    .into_iter()
                    .map(|(id, reply, warn)| (id, tool_reply(reply, warn))),
            );
        }
        Ok(results)
    }

    fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
        let text = response.content.as_deref().unwrap_or("");
        match self.stage.output_format.validate_with_recitation_fallback(
            text,
            self.state,
            self.recitation_fallback_active,
        ) {
            Ok(parsed) => Ok(parsed),
            Err(violation) => Err(ValidationError::FormatViolation(violation)),
        }
    }

    fn handle_provider_error(
        &mut self,
        error: &anyhow::Error,
        _attempt: usize,
        has_active_tools: bool,
    ) -> ErrorAction {
        let err_str = error.to_string();
        if crate::ai::session::is_malformed_tool_call_error(&err_str) {
            ErrorAction::RetryWithFeedback(crate::ai::session::malformed_tool_call_feedback(
                has_active_tools,
            ))
        } else if err_str.contains("RECITATION") || err_str.contains("blocked") {
            match &self.stage.policy.recitation_policy {
                RecitationPolicy::Fail => ErrorAction::Fail,
                RecitationPolicy::RetryWithReminder(reminder) => {
                    ErrorAction::RetryWithFeedback(reminder.clone())
                }
                RecitationPolicy::FallbackToFreeForm { reminder } => {
                    self.recitation_fallback_active = true;
                    ErrorAction::RetryWithFeedback(reminder.clone())
                }
            }
        } else {
            ErrorAction::Fail
        }
    }
}

#[async_trait]
impl<S: Send + Sync + 'static, T: DeserializeOwned + Send + 'static> ExecutableStage<S>
    for Stage<S, T>
{
    fn name(&self) -> &'static str {
        self.name
    }

    fn is_required(&self) -> bool {
        self.required
    }

    async fn execute_isolated(
        &self,
        env: &WorkflowEnv<'_>,
        state: &S,
        event_cb: Option<&(dyn Fn(WorkflowEvent) + Send + Sync)>,
    ) -> Result<(StageOutcome, StateMutation<S>)> {
        if let Some(ref predicate) = self.skip_if
            && predicate(state)
        {
            if let Some(cb) = event_cb {
                cb(WorkflowEvent::StageSkipped {
                    stage_name: self.name,
                });
            }
            return Ok((
                StageOutcome {
                    history: Vec::new(),
                    tokens_in: 0,
                    tokens_out: 0,
                    tokens_cached: 0,
                    skipped: true,
                    error: None,
                },
                Box::new(|_| {}),
            ));
        }

        if let Some(cb) = event_cb {
            cb(WorkflowEvent::StageStarted {
                stage_name: self.name,
            });
        }

        let system_prompt = if let Some(sys) = &self.system_prompt {
            sys.render_for_model(state, env.base_dir).await?
        } else {
            String::new()
        };

        let user_prompt = self
            .user_prompt
            .render_for_model(state, env.base_dir)
            .await?;
        let log_user_prompt = self.user_prompt.render_for_log(state);

        let stage_name = self.name;
        let active_board = self
            .swarm_board
            .clone()
            .or_else(|| self.swarm_board_fn.as_ref().and_then(|f| f(state)));
        let result = {
            let mut session = StageSession {
                stage: self,
                state,
                tools: env.tools.clone(),
                swarm_board: active_board.clone(),
                system_prompt,
                user_prompt,
                log_user_prompt,
                context_tag: env.context_tag.clone(),
                recitation_fallback_active: false,
                last_tool_call: None,
            };

            let runner = SessionRunner::new(env.provider.as_ref())
                .with_max_turns(self.policy.max_turns)
                .with_max_validation_attempts(self.policy.max_validation_attempts)
                .with_turn_callback(move |turn, max_turns| {
                    if let Some(cb) = event_cb {
                        cb(WorkflowEvent::StageTurn {
                            stage_name,
                            turn,
                            max_turns,
                        });
                    }
                });

            match runner.run(&mut session).await {
                Ok(res) => res,
                Err(err) => {
                    if let Some(ref board) = active_board
                        && let Some(seq) = board.release_on_failure(self.name)
                    {
                        tracing::debug!(
                            stage = self.name,
                            seq,
                            "Posted release notice on swarm board after stage failure"
                        );
                    }
                    return Err(err);
                }
            }
        };

        let tokens_in = u32::try_from(result.usage.prompt_tokens).unwrap_or(u32::MAX);
        let tokens_out = u32::try_from(result.usage.completion_tokens).unwrap_or(u32::MAX);
        let tokens_cached =
            u32::try_from(result.usage.cached_tokens.unwrap_or(0)).unwrap_or(u32::MAX);

        if let Some(cb) = event_cb {
            cb(WorkflowEvent::StageFinished {
                stage_name: self.name,
                tokens_in,
                tokens_out,
                tokens_cached,
            });
        }

        let outcome = StageOutcome {
            tokens_in,
            tokens_out,
            tokens_cached,
            history: result.history,
            skipped: false,
            error: None,
        };

        let reducer = self.reducer.clone();
        let mutation: StateMutation<S> = Box::new(move |s: &mut S| {
            reducer(s, result.output);
        });

        Ok((outcome, mutation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{AiRequest, AiRole, ProviderCapabilities};
    use crate::workflow::output::OutputFormat;
    use crate::workflow::prompt::PromptTemplate;
    use std::sync::Mutex;

    #[derive(Default, Clone)]
    struct EmptyState;

    /// Calls a tool on its first turn, then answers. Records every request so a
    /// test can check what the model was told about the tool call.
    struct ToolCallingProvider {
        turn: Mutex<usize>,
        seen: Mutex<Vec<AiRequest>>,
        calls: Vec<ToolCall>,
        calling_turns: usize,
    }

    impl ToolCallingProvider {
        /// One call to git_read_files per path, each missing the required
        /// revision argument, so every one of them is rejected.
        fn rejecting(paths: &[&str]) -> Self {
            Self {
                turn: Mutex::new(0),
                seen: Mutex::new(Vec::new()),
                calls: paths
                    .iter()
                    .enumerate()
                    .map(|(i, path)| ToolCall {
                        id: format!("call_{i}"),
                        function_name: "git_read_files".to_string(),
                        arguments: json!({ "files": [{ "path": path }] }),
                        thought_signature: None,
                    })
                    .collect(),
                calling_turns: 1,
            }
        }

        /// Distinct arguments prevent toolbox cache hits.
        fn probing(count: usize) -> Self {
            Self {
                turn: Mutex::new(0),
                seen: Mutex::new(Vec::new()),
                calls: (0..count)
                    .map(|i| ToolCall {
                        id: format!("call_{i}"),
                        function_name: "concurrency_probe".to_string(),
                        arguments: json!({ "n": i }),
                        thought_signature: None,
                    })
                    .collect(),
                calling_turns: 1,
            }
        }

        /// Repeated builds are expected and need no warning.
        fn local_exec(times: usize) -> Self {
            Self {
                turn: Mutex::new(0),
                seen: Mutex::new(Vec::new()),
                calls: (0..times)
                    .map(|i| ToolCall {
                        id: format!("call_{i}"),
                        function_name: "local_exec".to_string(),
                        arguments: json!({ "command": "true" }),
                        thought_signature: None,
                    })
                    .collect(),
                calling_turns: 1,
            }
        }

        /// Repeat the request on the next turn with the same arguments.
        fn repeated_next_turn(mut self) -> Self {
            self.calling_turns = 2;
            self
        }
    }

    #[async_trait]
    impl AiProvider for ToolCallingProvider {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.seen.lock().unwrap().push(request);
            let mut turn = self.turn.lock().unwrap();
            *turn += 1;
            if *turn <= self.calling_turns {
                return Ok(AiResponse {
                    content: None,
                    thought: None,
                    thought_signature: None,
                    tool_calls: Some(self.calls.clone()),
                    usage: None,
                    truncated: false,
                });
            }
            Ok(AiResponse {
                content: Some("done".to_string()),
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

    /// Only the three distinct requests should hit the barrier. Running
    /// everything sequentially or launching a fourth probe would deadlock.
    struct ConcurrencyProbe {
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait]
    impl crate::toolbox::framework::LlmTool<crate::toolbox::SashikoToolContext> for ConcurrencyProbe {
        fn name(&self) -> &'static str {
            "concurrency_probe"
        }

        fn description(&self) -> &'static str {
            "Test tool that waits for the rest of its batch."
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": { "n": { "type": "integer" } } })
        }

        async fn call(
            &self,
            _args: Value,
            _context: &crate::toolbox::SashikoToolContext,
        ) -> Result<Value> {
            self.barrier.wait().await;
            Ok(json!({ "ok": true }))
        }
    }

    #[tokio::test]
    async fn test_batch_runs_distinct_calls_concurrently_and_serializes_repeats() {
        let tmp = tempfile::tempdir().unwrap();
        let mut provider = ToolCallingProvider::probing(3);
        let mut repeat = provider.calls[0].clone();
        repeat.id = "repeat".into();
        provider.calls.insert(1, repeat);
        let provider = Arc::new(provider);
        let mut toolbox = ToolBox::new(tmp.path().to_path_buf());
        toolbox.register_tool(ConcurrencyProbe {
            barrier: Arc::new(tokio::sync::Barrier::new(3)),
        });
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(toolbox),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_concurrent")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let run = stage.execute_isolated(&env, &EmptyState, None);
        let (_outcome, _mutation) = tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("exactly three distinct calls must reach the barrier together")
            .expect("the stage must not end");
        let seen = provider.seen.lock().unwrap();
        let repeat = seen[1]
            .messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("repeat"))
            .unwrap();
        let reply: Value = serde_json::from_str(repeat.content.as_deref().unwrap()).unwrap();
        assert_eq!(reply["sashiko_warning"], REPEAT_WARNING);
        assert!(reply["output"].as_str().unwrap().contains("Same result"));
    }

    fn tool_session(
        stage: &Stage<EmptyState, String>,
        tools: ToolBox,
    ) -> StageSession<'_, EmptyState, String> {
        StageSession {
            stage,
            state: &EmptyState,
            tools: Arc::new(tools),
            swarm_board: stage.swarm_board.clone(),
            system_prompt: String::new(),
            user_prompt: String::new(),
            log_user_prompt: String::new(),
            context_tag: None,
            recitation_fallback_active: false,
            last_tool_call: None,
        }
    }

    #[derive(Default)]
    struct RetryProbe {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl crate::toolbox::framework::LlmTool<crate::toolbox::SashikoToolContext> for RetryProbe {
        fn name(&self) -> &'static str {
            "retry_probe"
        }

        fn description(&self) -> &'static str {
            "Fails once, fails slowly or returns a delayed result."
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": {
                "slow": { "type": "boolean" }, "late_success": { "type": "boolean" }
            } })
        }

        async fn call(&self, args: Value, _: &crate::toolbox::SashikoToolContext) -> Result<Value> {
            let n = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if args["late_success"] == true {
                tokio::time::sleep(TOOL_COMMAND_TIMEOUT * 2).await;
                return Ok(Value::String("data".repeat(4096)));
            }
            if args["slow"] == true {
                tokio::time::sleep(TOOL_COMMAND_TIMEOUT * 3 / 4).await;
                anyhow::bail!("slow failure");
            }
            if n == 0 {
                anyhow::bail!("temporary failure");
            }
            Ok(json!("recovered"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_late_success_is_available_once_per_batch_after_retry_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tools = ToolBox::new(tmp.path().to_path_buf());
        let probe = RetryProbe::default();
        let attempts = probe.attempts.clone();
        tools.register_tool(probe);
        let stage = Stage::builder("retry")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .build();
        let mut session = tool_session(&stage, tools);
        let call = |id: &str| ToolCall {
            id: id.into(),
            function_name: "retry_probe".into(),
            arguments: json!({"late_success": true}),
            thought_signature: None,
        };
        let replies = session
            .call_tools(vec![call("a"), call("b"), call("c")])
            .await
            .unwrap();
        let data = "data".repeat(4096);
        assert_eq!(replies[0].1, data);
        for ((id, reply), expected) in replies[1..].iter().zip(["b", "c"]) {
            assert_eq!(id, expected);
            assert_eq!(
                reply,
                &json!({
                    "output": "Same result as the preceding call in this batch.",
                    "sashiko_warning": REPEAT_WARNING,
                })
            );
        }
        // A new turn gets the full result, not a reference into an earlier batch.
        let next = session.call_tools(vec![call("d")]).await.unwrap();
        assert_eq!(next[0].1, format!("{data}\n\n[Sashiko: {REPEAT_WARNING}]"));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_same_batch_retries_share_a_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tools = ToolBox::new(tmp.path().to_path_buf());
        let probe = RetryProbe::default();
        let attempts = probe.attempts.clone();
        tools.register_tool(probe);
        let stage = Stage::builder("retry")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .build();
        let mut session = tool_session(&stage, tools);
        let call = |id: &str| ToolCall {
            id: id.into(),
            function_name: "retry_probe".into(),
            arguments: json!({"slow": true}),
            thought_signature: None,
        };

        // The first fails, the second runs out of time and the third
        // must not even start. All three must still get ordered replies.
        let replies = session
            .call_tools(vec![call("a"), call("b"), call("c")])
            .await
            .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
        let timed_out = json!({
            "error": "Time limit for repeated requests in this batch reached",
            "sashiko_warning": REPEAT_WARNING,
        });
        assert_eq!(
            replies,
            [
                ("a".into(), json!({"error": "slow failure"})),
                ("b".into(), timed_out.clone()),
                ("c".into(), timed_out),
            ]
        );
        // The next turn starts with a fresh budget.
        let next = session.call_tools(vec![call("d")]).await.unwrap();
        assert_eq!(next[0].1["error"], "slow failure");
        assert_eq!(next[0].1["sashiko_warning"], REPEAT_WARNING);
    }

    #[tokio::test]
    async fn test_identical_retry_can_recover_after_a_tool_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tools = ToolBox::new(tmp.path().to_path_buf());
        tools.register_tool(RetryProbe::default());
        let stage: Stage<EmptyState, String> = Stage::builder("retry")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .build();
        let mut session = tool_session(&stage, tools);

        let first = session.call_tool("retry_probe", json!({})).await.unwrap();
        assert_eq!(first, json!({ "error": "temporary failure" }));
        let retry = session.call_tool("retry_probe", json!({})).await.unwrap();
        assert_eq!(retry, format!("recovered\n\n[Sashiko: {REPEAT_WARNING}]"));
        // Other stages sharing this toolbox must not inherit the warning.
        let cached = session.tools.call("retry_probe", json!({})).await.unwrap();
        assert_eq!(cached, "recovered");
    }

    #[tokio::test]
    async fn test_repeated_board_posts_keep_the_original_claim_and_release_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let board = Arc::new(SwarmBoard::new());
        let stage = Stage::builder("claim")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .swarm_board(board.clone())
            .build();
        let mut session = tool_session(&stage, ToolBox::new(tmp.path().to_path_buf()));
        let post = |id: &str, text: &str| ToolCall {
            id: id.into(),
            function_name: "post_message".into(),
            arguments: json!({ "text": text }),
            thought_signature: None,
        };
        let claim = "[claim] file.c:12";
        let release = "[released] #1";
        let first = session
            .call_tool("post_message", json!({"text": claim}))
            .await
            .unwrap();
        assert_eq!(first, json!({"status": "posted", "seq": 1}));
        let replies = session
            .call_tools(vec![
                post("retry", claim),
                post("release", release),
                post("retry_release", release),
            ])
            .await
            .unwrap();
        assert_eq!(
            replies[0].1,
            json!({"status":"already_posted","seq":1,"sashiko_warning":REPEAT_WARNING})
        );
        assert_eq!(replies[1].1, json!({"status":"posted","seq":2}));
        assert_eq!(
            replies[2].1,
            json!({"status":"already_posted","seq":2,"sashiko_warning":REPEAT_WARNING})
        );
        assert_eq!(board.stats().total_posts, 2);
        // A later claim after a release must have a new sequence number.
        let next = session
            .call_tool("post_message", json!({"text": claim}))
            .await
            .unwrap();
        assert_eq!(next, json!({"status": "posted", "seq": 3}));
    }

    #[tokio::test]
    async fn test_repeated_call_in_batch_preserves_error_and_id() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::rejecting(&["a", "a"]));
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_dup")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a duplicate call must not end the stage");

        let seen = provider.seen.lock().unwrap();
        let replies: Vec<_> = seen[1]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| {
                let reply: Value = serde_json::from_str(m.content.as_deref().unwrap()).unwrap();
                (m.tool_call_id.as_deref().unwrap(), reply)
            })
            .collect();
        assert_eq!(
            replies,
            [
                ("call_0", json!({ "error": "Missing revision" })),
                (
                    "call_1",
                    json!({ "error": "Missing revision", "sashiko_warning": REPEAT_WARNING })
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_consecutive_local_exec_calls_keep_order_and_do_not_warn() {
        // With two builds left, both A calls in A, A, B must reach the
        // build lock before B. Grouping the two As lets B take the last slot.
        let tmp = tempfile::tempdir().unwrap();
        let mut provider = ToolCallingProvider::local_exec(3);
        provider.calls[2].arguments = json!({"command":"false"});
        let provider = Arc::new(provider);
        let toolbox = ToolBox::new_with_local_exec(
            tmp.path().to_path_buf(),
            vec!["true".to_string(), "false".to_string()],
            30,
            Arc::new(std::sync::atomic::AtomicUsize::new(
                crate::toolbox::local_exec::MAX_LOCAL_EXEC_CALLS - 2,
            )),
        );
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(toolbox),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_dup_local_exec")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a repeated build must not end the stage");

        let seen = provider.seen.lock().unwrap();
        let replies: Vec<String> = seen[1]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(replies.len(), 3);
        assert!(replies[2].contains("budget"));
        assert!(
            replies[..2]
                .iter()
                .all(|r| !r.contains(REPEAT_WARNING) && r.contains("exit_code")),
            "local_exec calls must be exempt from the repeat warning: {replies:?}"
        );
    }

    #[tokio::test]
    async fn test_local_exec_repeat_does_not_warn_across_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::local_exec(1).repeated_next_turn());
        let toolbox = ToolBox::new_with_local_exec(
            tmp.path().to_path_buf(),
            vec!["true".to_string()],
            30,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(toolbox),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_dup_local_exec_turns")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a repeated build must not end the stage");

        let seen = provider.seen.lock().unwrap();
        let replies: Vec<String> = seen[2]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(replies.len(), 2);
        assert!(
            replies
                .iter()
                .all(|r| !r.contains(REPEAT_WARNING) && r.contains("exit_code")),
            "local_exec calls must be exempt across turns: {replies:?}"
        );
    }

    #[tokio::test]
    async fn test_duplicate_tool_call_warns_across_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::rejecting(&["a"]).repeated_next_turn());
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_dup_turns")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a duplicate call must not end the stage");

        let seen = provider.seen.lock().unwrap();
        let replies: Vec<String> = seen[2]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(replies.len(), 2);
        assert!(!replies[0].contains(REPEAT_WARNING));
        assert!(replies[1].contains(REPEAT_WARNING));
        assert!(replies.iter().all(|r| r.contains("Missing revision")));
    }

    #[tokio::test]
    async fn test_non_consecutive_duplicate_tool_call_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::rejecting(&["a", "b", "a"]));
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_dup_gap")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a non-consecutive repeat must not end the stage");

        let seen = provider.seen.lock().unwrap();
        let replies: Vec<String> = seen[1]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(replies.len(), 3);
        assert!(
            replies
                .iter()
                .all(|r| !r.contains(REPEAT_WARNING) && r.contains("Missing revision")),
            "only adjacent repeats should warn: {:?}",
            replies
        );
    }

    #[tokio::test]
    async fn test_batched_tool_results_keep_their_call_order() {
        // join_all preserves the input order, which is what keeps a tool
        // result next to its call on the Gemini path, where the result
        // carries only the function name and not the call id.
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::rejecting(&["a", "b", "c"]));
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_batch")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a batch of rejected calls must not end the stage");

        let seen = provider.seen.lock().unwrap();
        let ids: Vec<_> = seen[1]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| m.tool_call_id.clone().unwrap_or_default())
            .collect();
        assert_eq!(ids, vec!["call_0", "call_1", "call_2"]);
    }

    #[tokio::test]
    async fn test_rejected_tool_call_is_reported_to_the_model_not_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::rejecting(&["x"]));
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("tool_error")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("a rejected tool call must not end the stage");

        // The model must have been handed the error and given another turn.
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the model should get a second turn");
        let tool_reply = seen[1]
            .messages
            .iter()
            .find(|m| m.role == AiRole::Tool)
            .expect("the second request should carry the tool result");
        assert!(
            tool_reply
                .content
                .as_deref()
                .unwrap_or("")
                .contains("error"),
            "the model should see the tool's error: {:?}",
            tool_reply.content
        );
    }

    struct RecitationThenFreeFormProvider {
        turn: Mutex<usize>,
    }

    #[async_trait]
    impl AiProvider for RecitationThenFreeFormProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            let mut turn = self.turn.lock().unwrap();
            *turn += 1;
            if *turn == 1 {
                anyhow::bail!("Gemini API blocked response (finish reason: RECITATION)");
            }
            Ok(AiResponse {
                content: Some("Summary without verbatim diff quotes.".to_string()),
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
    async fn test_recitation_fallback_skips_text_validator() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(RecitationThenFreeFormProvider {
            turn: Mutex::new(0),
        });
        let env = WorkflowEnv {
            provider,
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("report")
            .user_prompt(PromptTemplate::new("generate report"))
            .output_format(OutputFormat::text_with_validator(
                |text, _| {
                    if !text.lines().any(|l| l.starts_with('>')) {
                        Err("missing '>' quote".to_string())
                    } else {
                        Ok(())
                    }
                },
                |v| v.to_string(),
            ))
            .policy(StagePolicy {
                recitation_policy: RecitationPolicy::FallbackToFreeForm {
                    reminder: "Do not quote code verbatim.".to_string(),
                },
                ..Default::default()
            })
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("recitation fallback should accept non-quoted text response");
    }

    struct MalformedToolCallThenTextProvider {
        seen: Mutex<Vec<AiRequest>>,
        reply: String,
    }

    #[async_trait]
    impl AiProvider for MalformedToolCallThenTextProvider {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            let mut seen = self.seen.lock().unwrap();
            seen.push(request);
            if seen.len() == 1 {
                anyhow::bail!(
                    "Gemini candidate failed tool call (finish reason: MALFORMED_FUNCTION_CALL)"
                );
            }
            Ok(AiResponse {
                content: Some(self.reply.clone()),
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
    async fn test_malformed_function_call_retries_with_no_tools_feedback_and_keeps_validator() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(MalformedToolCallThenTextProvider {
            seen: Mutex::new(Vec::new()),
            reply: "Valid plain-text summary without backticks.".to_string(),
        });
        let env = WorkflowEnv {
            provider: provider.clone(),
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };

        let stage: Stage<EmptyState, String> = Stage::builder("summary")
            .user_prompt(PromptTemplate::new("summarize patch"))
            .output_format(OutputFormat::text_with_validator(
                |text, _| {
                    if text.contains('`') || text.trim().is_empty() {
                        Err("invalid summary".to_string())
                    } else {
                        Ok(())
                    }
                },
                |v| v.to_string(),
            ))
            .policy(StagePolicy {
                tools: ToolScope::None,
                max_turns: 1,
                recitation_policy: RecitationPolicy::FallbackToFreeForm {
                    reminder: "recitation reminder".to_string(),
                },
                ..Default::default()
            })
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();

        let (_outcome, _mutation) = stage
            .execute_isolated(&env, &EmptyState, None)
            .await
            .expect("tool-free stage must recover from MALFORMED_FUNCTION_CALL");

        {
            let seen = provider.seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            let retry_msg = seen[1]
                .messages
                .last()
                .and_then(|m| m.content.as_deref())
                .unwrap_or("");
            assert!(
                retry_msg.contains("No tools are available in this stage"),
                "expected no-tools feedback, got {retry_msg:?}"
            );
        }

        // Verify recitation_fallback_active was NOT enabled by MALFORMED_FUNCTION_CALL:
        // an invalid response containing backticks must still be rejected by the validator.
        let bad_provider = Arc::new(MalformedToolCallThenTextProvider {
            seen: Mutex::new(Vec::new()),
            reply: "Invalid `backtick` summary".to_string(),
        });
        let bad_env = WorkflowEnv {
            provider: bad_provider,
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };
        assert!(
            stage
                .execute_isolated(&bad_env, &EmptyState, None)
                .await
                .is_err(),
            "output validator must remain active after MALFORMED_FUNCTION_CALL retry"
        );
    }

    struct ScriptedBoardProvider {
        turn: Mutex<usize>,
        seen: Mutex<Vec<AiRequest>>,
        turns_calls: Vec<Vec<ToolCall>>,
        fail_after_tools: bool,
    }

    #[async_trait]
    impl AiProvider for ScriptedBoardProvider {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.seen.lock().unwrap().push(request);
            let mut turn = self.turn.lock().unwrap();
            let idx = *turn;
            *turn += 1;
            if let Some(calls) = self.turns_calls.get(idx) {
                return Ok(AiResponse {
                    content: None,
                    thought: None,
                    thought_signature: None,
                    tool_calls: Some(calls.clone()),
                    usage: None,
                    truncated: false,
                });
            }
            if self.fail_after_tools {
                anyhow::bail!("simulated provider failure after board post");
            }
            Ok(AiResponse {
                content: Some("done".to_string()),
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
    async fn test_swarm_board_tools_are_scoped_to_attached_stages() {
        let tmp = tempfile::tempdir().unwrap();
        let board = Arc::new(SwarmBoard::new());
        let tools = Arc::new(ToolBox::new(tmp.path().to_path_buf()));

        let post_call = ToolCall {
            id: "c1".to_string(),
            function_name: "post_message".to_string(),
            arguments: json!({
                "text": "mm/page_alloc.c:alloc_pages — leak on error path"
            }),
            thought_signature: None,
        };

        // Stage WITH swarm_board receives post_message and read_board declarations.
        let p_with = Arc::new(ScriptedBoardProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            turns_calls: vec![vec![post_call.clone()]],
            fail_after_tools: false,
        });
        let env_with = WorkflowEnv {
            provider: p_with.clone(),
            tools: Arc::clone(&tools),
            base_dir: tmp.path(),
            context_tag: None,
        };
        let with_board: Stage<EmptyState, String> = Stage::builder("resources")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .swarm_board(Arc::clone(&board))
            .build();
        let (_outcome, _mutation) = with_board
            .execute_isolated(&env_with, &EmptyState, None)
            .await
            .expect("stage with board must succeed");

        {
            let seen = p_with.seen.lock().unwrap();
            let tool_names: Vec<&str> = seen[0]
                .tools
                .as_ref()
                .expect("tools present")
                .iter()
                .map(|t| t.name.as_str())
                .collect();
            assert!(tool_names.contains(&"post_message"));
            assert!(tool_names.contains(&"read_board"));
            assert!(!tool_names.contains(&"swarm"));
            assert!(!tool_names.contains(&"swarm_wait"));
            let mut sorted = tool_names.clone();
            sorted.sort();
            assert_eq!(tool_names, sorted, "tool declarations must be sorted");
        }

        // Stage WITHOUT swarm_board does not see or execute board tools.
        let p_without = Arc::new(ScriptedBoardProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            turns_calls: vec![vec![post_call]],
            fail_after_tools: false,
        });
        let env_without = WorkflowEnv {
            provider: p_without.clone(),
            tools: Arc::clone(&tools),
            base_dir: tmp.path(),
            context_tag: None,
        };
        let without_board: Stage<EmptyState, String> = Stage::builder("verification")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .build();
        let (_outcome, _mutation) = without_board
            .execute_isolated(&env_without, &EmptyState, None)
            .await
            .expect("stage without board must convert rejected tool call to tool error");

        {
            let seen = p_without.seen.lock().unwrap();
            let tool_names: Vec<&str> = seen[0]
                .tools
                .as_ref()
                .expect("tools present")
                .iter()
                .map(|t| t.name.as_str())
                .collect();
            assert!(!tool_names.contains(&"post_message"));
            assert!(!tool_names.contains(&"read_board"));
            let reply = seen[1]
                .messages
                .iter()
                .find(|m| m.role == AiRole::Tool)
                .and_then(|m| m.content.as_deref())
                .unwrap_or("");
            assert!(
                reply.contains("Tool not found in registry"),
                "unattached stage must not invoke post_message, got: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn test_swarm_board_bypasses_cache_stamps_agent_and_allows_repeated_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let board = Arc::new(SwarmBoard::new());
        let shared_tools = Arc::new(ToolBox::new(tmp.path().to_path_buf()));

        // Stage 1 reads an empty board twice in a row with identical args, then posts.
        let p1 = Arc::new(ScriptedBoardProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            turns_calls: vec![
                vec![ToolCall {
                    id: "r1".to_string(),
                    function_name: "read_board".to_string(),
                    arguments: json!({}),
                    thought_signature: None,
                }],
                vec![ToolCall {
                    id: "r2".to_string(),
                    function_name: "read_board".to_string(),
                    arguments: json!({}),
                    thought_signature: None,
                }],
                vec![ToolCall {
                    id: "p1".to_string(),
                    function_name: "post_message".to_string(),
                    arguments: json!({
                        "text": "drivers/foo/bar.c:bar_remove — UAF in workqueue race"
                    }),
                    thought_signature: None,
                }],
            ],
            fail_after_tools: false,
        });
        let env1 = WorkflowEnv {
            provider: p1.clone(),
            tools: Arc::clone(&shared_tools),
            base_dir: tmp.path(),
            context_tag: None,
        };
        let stage1: Stage<EmptyState, String> = Stage::builder("locking")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .swarm_board(Arc::clone(&board))
            .build();
        let (_outcome, _mutation) = stage1
            .execute_isolated(&env1, &EmptyState, None)
            .await
            .unwrap();

        // Repeated identical read_board({}) must not warn.
        {
            let seen = p1.seen.lock().unwrap();
            let second_read_reply = seen[2]
                .messages
                .iter()
                .filter(|m| m.role == AiRole::Tool)
                .nth(1)
                .and_then(|m| m.content.as_deref())
                .unwrap_or("");
            assert!(
                !second_read_reply.contains(REPEAT_WARNING)
                    && second_read_reply.contains("messages"),
                "read_board must be repeatable, got: {second_read_reply}"
            );
        }

        // Stage 2 calls read_board({}) with IDENTICAL args against the SAME ToolBox
        // and must see Stage 1's fresh message (not a cached empty response).
        let p2 = Arc::new(ScriptedBoardProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            turns_calls: vec![vec![ToolCall {
                id: "r3".to_string(),
                function_name: "read_board".to_string(),
                arguments: json!({}),
                thought_signature: None,
            }]],
            fail_after_tools: false,
        });
        let env2 = WorkflowEnv {
            provider: p2.clone(),
            tools: Arc::clone(&shared_tools),
            base_dir: tmp.path(),
            context_tag: None,
        };
        let stage2: Stage<EmptyState, String> = Stage::builder("resources")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .swarm_board(Arc::clone(&board))
            .build();
        let (_outcome, _mutation) = stage2
            .execute_isolated(&env2, &EmptyState, None)
            .await
            .unwrap();

        let reply2_str = p2
            .seen
            .lock()
            .unwrap()
            .get(1)
            .unwrap()
            .messages
            .iter()
            .find(|m| m.role == AiRole::Tool)
            .and_then(|m| m.content.as_deref())
            .unwrap()
            .to_string();
        let reply2: Value = serde_json::from_str(&reply2_str).unwrap();
        assert_eq!(reply2["head"], 1);
        assert_eq!(reply2["messages"][0]["seq"], 1);
        assert_eq!(reply2["messages"][0]["agent"], "locking");
    }

    #[tokio::test]
    async fn test_failed_stage_posts_release_on_swarm_board() {
        let tmp = tempfile::tempdir().unwrap();
        let board = Arc::new(SwarmBoard::new());
        let tools = Arc::new(ToolBox::new(tmp.path().to_path_buf()));

        let p_fail = Arc::new(ScriptedBoardProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            turns_calls: vec![vec![ToolCall {
                id: "c1".to_string(),
                function_name: "post_message".to_string(),
                arguments: json!({
                    "text": "fs/ext4/inode.c:ext4_sync — missing unlock"
                }),
                thought_signature: None,
            }]],
            fail_after_tools: true,
        });
        let env = WorkflowEnv {
            provider: p_fail,
            tools,
            base_dir: tmp.path(),
            context_tag: None,
        };
        let stage: Stage<EmptyState, String> = Stage::builder("locking")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .swarm_board(Arc::clone(&board))
            .build();

        let err = match stage.execute_isolated(&env, &EmptyState, None).await {
            Ok(_) => panic!("simulated provider failure must return Err"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("simulated provider failure"));

        let read = board.read_board("resources", Some(0), None, None);
        assert_eq!(read.head, 2);
        assert_eq!(read.messages[1].agent, "locking");
        assert_eq!(read.messages[1].text, "[released] #1");
    }

    #[tokio::test]
    async fn test_swarm_board_from_state_resolves_board_per_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let board = Arc::new(SwarmBoard::new());
        let state = Some(Arc::clone(&board));
        let provider = Arc::new(ScriptedBoardProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            turns_calls: vec![vec![ToolCall {
                id: "c1".to_string(),
                function_name: "post_message".to_string(),
                arguments: json!({
                    "text": "ref: mm/slub.c:10-20 — caller holds slab_mutex"
                }),
                thought_signature: None,
            }]],
            fail_after_tools: false,
        });
        let env = WorkflowEnv {
            provider,
            tools: Arc::new(ToolBox::new(tmp.path().to_path_buf())),
            base_dir: tmp.path(),
            context_tag: None,
        };
        let stage: Stage<Option<Arc<SwarmBoard>>, String> = Stage::builder("coordinator")
            .user_prompt(PromptTemplate::new("go"))
            .output_format(OutputFormat::text())
            .tools(ToolScope::All)
            .max_turns(3)
            .swarm_board_from_state(|s: &Option<Arc<SwarmBoard>>| s.clone())
            .build();

        let _ = stage.execute_isolated(&env, &state, None).await.unwrap();
        assert_eq!(board.stats().total_posts, 1);
        assert_eq!(board.stats().posts_by_stage.get("coordinator"), Some(&1));
        assert_eq!(
            board.extract_code_references(10),
            vec!["mm/slub.c:10-20 — caller holds slab_mutex".to_string()]
        );
    }
}
