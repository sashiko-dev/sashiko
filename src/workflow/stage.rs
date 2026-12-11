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

use crate::ai::{
    AiMessage, AiProvider, AiResponse, AiResponseFormat, AiTool, ErrorAction, LlmSession,
    ReasoningEffort, SessionRunner, ToolCall, ValidationError,
};
use crate::toolbox::ToolBox;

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
        }
    }
}

/// Dynamic adapter bridging [`Stage`] to [`LlmSession`].
struct StageSession<'a, S, T> {
    stage: &'a Stage<S, T>,
    state: &'a S,
    tools: Arc<ToolBox>,
    system_prompt: String,
    user_prompt: String,
    log_user_prompt: String,
    context_tag: Option<String>,
    recitation_fallback_active: bool,
    /// Name and arguments of the last call run, for the duplicate guard below.
    last_tool_call: Option<(String, Value)>,
}

impl<S, T> StageSession<'_, S, T> {
    fn stage_allows_tool(&self, name: &str) -> bool {
        let normalized = name.trim().to_ascii_lowercase();
        let allowed_by_scope = match &self.stage.policy.tools {
            ToolScope::None => false,
            ToolScope::All => true,
            ToolScope::Selected(names) => names
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&normalized)),
        };
        if !allowed_by_scope {
            return false;
        }
        if crate::toolbox::spec_tools::is_spec_tool_name(&normalized) {
            return self.tools.has_docs_for_stage(self.stage.name);
        }
        true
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
        match &self.stage.policy.tools {
            ToolScope::None => None,
            ToolScope::All => Some(self.tools.get_declarations_for_patch()),
            ToolScope::Selected(names) => {
                let all = self.tools.get_declarations_for_stage(self.stage.name);
                Some(
                    all.into_iter()
                        .filter(|t| names.contains(&t.name))
                        .collect(),
                )
            }
        }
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
        let repeated = self
            .last_tool_call
            .as_ref()
            .is_some_and(|last| last.0 == name && last.1 == args)
            && name != "local_exec";
        if repeated {
            tracing::warn!("Blocked duplicate tool call: {} with args {:?}", name, args);
            return Ok(json!({
                "error": "Duplicate tool call blocked. Please change parameters or use a different tool."
            }));
        }
        self.last_tool_call = Some((name.to_string(), args.clone()));
        if !self.stage_allows_tool(name) {
            return Ok(json!({
                "error": format!(
                    "Tool '{}' is not permitted in stage '{}'.",
                    name, self.stage.name
                )
            }));
        }
        match self.tools.call_for_stage(self.stage.name, name, args).await {
            Ok(v) => Ok(v),
            Err(e) => Ok(json!({ "error": e.to_string() })),
        }
    }

    async fn call_tools(&mut self, calls: Vec<ToolCall>) -> Result<Vec<(String, Value)>> {
        let mut results: Vec<Option<(String, Value)>> = vec![None; calls.len()];
        let mut to_run = Vec::new();

        for (idx, call) in calls.into_iter().enumerate() {
            let repeated = self
                .last_tool_call
                .as_ref()
                .is_some_and(|last| last.0 == call.function_name && last.1 == call.arguments)
                && call.function_name != "local_exec";
            if repeated {
                tracing::warn!(
                    "Blocked duplicate tool call: {} with args {:?}",
                    call.function_name,
                    call.arguments
                );
                results[idx] = Some((
                    call.id,
                    json!({
                        "error": "Duplicate tool call blocked. Please change parameters or use a different tool."
                    }),
                ));
            } else {
                self.last_tool_call = Some((call.function_name.clone(), call.arguments.clone()));
                if !self.stage_allows_tool(&call.function_name) {
                    results[idx] = Some((
                        call.id,
                        json!({
                            "error": format!(
                                "Tool '{}' is not permitted in stage '{}'.",
                                call.function_name, self.stage.name
                            )
                        }),
                    ));
                } else {
                    to_run.push((idx, call));
                }
            }
        }

        let stage_name = self.stage.name;
        let futures = to_run.into_iter().map(|(idx, call)| {
            let tools = self.tools.clone();
            async move {
                // A rejected call is the model's to read and correct. The
                // trait default propagates the error instead, which ends the
                // stage and with it the review.
                let res = match tools
                    .call_for_stage(stage_name, &call.function_name, call.arguments)
                    .await
                {
                    Ok(v) => v,
                    Err(e) => json!({ "error": e.to_string() }),
                };
                (idx, (call.id, res))
            }
        });
        for (idx, res) in futures_util::future::join_all(futures).await {
            results[idx] = Some(res);
        }

        Ok(results.into_iter().flatten().collect())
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

        let mut user_prompt = self
            .user_prompt
            .render_for_model(state, env.base_dir)
            .await?;
        let mut log_user_prompt = self.user_prompt.render_for_log(state);

        // Append stage-scoped external documentation guidance to the user prompt
        // rather than the shared system prompt so parallel stages keep an identical
        // system-prompt prefix for provider prompt caching.
        let scope_allows_specs = match &self.policy.tools {
            ToolScope::None => false,
            ToolScope::All => true,
            ToolScope::Selected(names) => names
                .iter()
                .any(|n| crate::toolbox::spec_tools::is_spec_tool_name(&n.to_ascii_lowercase())),
        };
        if scope_allows_specs && let Some(doc_hint) = env.tools.doc_prompt_hint_for_stage(self.name)
        {
            user_prompt.push_str("\n\n");
            user_prompt.push_str(&doc_hint);
            log_user_prompt.push_str("\n\n");
            log_user_prompt.push_str(&doc_hint);
        }

        let stage_name = self.name;
        let result = {
            let mut session = StageSession {
                stage: self,
                state,
                tools: env.tools.clone(),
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

            runner.run(&mut session).await?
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

        /// One call to the concurrency probe per index, so the batch carries
        /// distinct arguments and neither the cache nor the duplicate guard
        /// collapses it.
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

        /// `times` identical calls to local_exec, which the duplicate guard
        /// must exempt so a build retry is not mistaken for a loop.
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

        /// Emit the same batch again on the next turn, so a test can reach the
        /// duplicate guard across two call_tools invocations.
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

    /// Blocks until every call in the batch is in flight. Under a sequential
    /// implementation the first call never returns.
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
    async fn test_a_batch_of_tool_calls_runs_concurrently() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::probing(3));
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
            .expect("the batch must run concurrently; a sequential loop never clears the barrier")
            .expect("the stage must not end");
    }

    #[tokio::test]
    async fn test_consecutive_duplicate_tool_call_is_blocked() {
        // Loop prevention: the same call twice in a row is answered with a
        // synthetic error rather than run again.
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
        let replies: Vec<String> = seen[1]
            .messages
            .iter()
            .filter(|m| m.role == AiRole::Tool)
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(replies.len(), 2);
        assert!(
            !replies[0].contains("Duplicate tool call blocked"),
            "the first of the pair runs: {}",
            replies[0]
        );
        assert!(
            replies[1].contains("Duplicate tool call blocked"),
            "the repeat is blocked: {}",
            replies[1]
        );
    }

    #[tokio::test]
    async fn test_consecutive_local_exec_calls_are_not_blocked() {
        // A build tool may legitimately repeat the same command; the loop
        // guard must not swallow the second call.
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(ToolCallingProvider::local_exec(2));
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
        assert_eq!(replies.len(), 2);
        assert!(
            replies
                .iter()
                .all(|r| !r.contains("Duplicate tool call blocked")),
            "local_exec calls must be exempt from the duplicate guard: {replies:?}"
        );
    }

    #[tokio::test]
    async fn test_local_exec_repeat_is_not_blocked_across_turns() {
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
                .all(|r| !r.contains("Duplicate tool call blocked")),
            "local_exec calls must be exempt across turns: {replies:?}"
        );
    }

    #[tokio::test]
    async fn test_duplicate_tool_call_is_blocked_across_turns() {
        // The guard is per session, not per batch: the repeat here arrives on
        // the turn after the call it repeats.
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
        assert!(
            !replies[0].contains("Duplicate tool call blocked"),
            "the first turn's call runs: {}",
            replies[0]
        );
        assert!(
            replies[1].contains("Duplicate tool call blocked"),
            "the next turn's repeat is blocked: {}",
            replies[1]
        );
    }

    #[tokio::test]
    async fn test_non_consecutive_duplicate_tool_call_runs() {
        // Only a consecutive repeat is blocked, so the second "a" runs because
        // "b" separates it from the first.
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
                .all(|r| !r.contains("Duplicate tool call blocked")),
            "none of the three is blocked: {:?}",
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

    #[tokio::test]
    async fn test_stage_scoped_external_docs_declarations_and_hints() {
        use crate::toolbox::spec_tools::{IndexedSpecCorpus, LoadedDocSource, SpecChunkRecord};

        let tmp = tempfile::tempdir().unwrap();
        let corpus = IndexedSpecCorpus::from_chunks_and_sources(
            vec![
                SpecChunkRecord {
                    chunk_id: "hw-1".to_string(),
                    subsystem: "HW Manual".to_string(),
                    source_file: "hw.txt".to_string(),
                    section_title: "PKTE_CFG Register".to_string(),
                    page_range: "p.1".to_string(),
                    paths: Vec::new(),
                    symbols: Vec::new(),
                    anchors: vec!["PKTE_CFG".to_string()],
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "BIT(1) resets ring.".to_string(),
                    doc_source: "hw_specs".to_string(),
                    is_builtin_note: false,
                },
                SpecChunkRecord {
                    chunk_id: "sec-1".to_string(),
                    subsystem: "Threat Model".to_string(),
                    source_file: "tm.md".to_string(),
                    section_title: "Trust Boundary".to_string(),
                    page_range: "L1-L10".to_string(),
                    paths: Vec::new(),
                    symbols: Vec::new(),
                    anchors: Vec::new(),
                    bridged_files: Vec::new(),
                    bridged_symbols: Vec::new(),
                    tokens: 20,
                    body: "Untrusted guest DMA.".to_string(),
                    doc_source: "threat_model".to_string(),
                    is_builtin_note: false,
                },
            ],
            vec![
                LoadedDocSource {
                    name: "hw_specs".to_string(),
                    stages: vec!["hardware".to_string()],
                    prompt_hint: Some("Consult hardware datasheets.".to_string()),
                    paths: Vec::new(),
                    is_builtin_note: false,
                    skipped_toc_lines: 0,
                },
                LoadedDocSource {
                    name: "threat_model".to_string(),
                    stages: vec!["security".to_string()],
                    prompt_hint: Some("Consult custom threat model.".to_string()),
                    paths: Vec::new(),
                    is_builtin_note: false,
                    skipped_toc_lines: 0,
                },
            ],
        )
        .unwrap();

        let mut tb = ToolBox::new(tmp.path().to_path_buf());
        tb.enable_spec_tools(corpus);
        let tools = Arc::new(tb);

        // 1. Security stage sees spec_* tools and ONLY the threat_model prompt hint.
        let sec_provider = Arc::new(ToolCallingProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            calls: Vec::new(),
            calling_turns: 0,
        });
        let sec_env = WorkflowEnv {
            provider: sec_provider.clone(),
            tools: tools.clone(),
            base_dir: tmp.path(),
            context_tag: None,
        };
        let sec_stage: Stage<EmptyState, String> = Stage::builder("security")
            .user_prompt(PromptTemplate::new("audit security"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();
        let (_outcome, _mutation) = sec_stage
            .execute_isolated(&sec_env, &EmptyState, None)
            .await
            .unwrap();
        {
            let seen = sec_provider.seen.lock().unwrap();
            let req = &seen[0];
            let tool_names: Vec<&str> = req
                .tools
                .as_ref()
                .unwrap()
                .iter()
                .map(|t| t.name.as_str())
                .collect();
            assert!(tool_names.contains(&"spec_search"));
            let user_msg = req.messages[0].content.as_deref().unwrap_or("");
            assert!(user_msg.contains("Consult custom threat model."));
            assert!(!user_msg.contains("Consult hardware datasheets."));
        }

        // 2. Locking stage shares uniform ToolScope::All declarations (preserving
        // provider prompt-cache prefixes), gets NO doc hint, and refuses hallucinated calls.
        let lock_provider = Arc::new(ToolCallingProvider {
            turn: Mutex::new(0),
            seen: Mutex::new(Vec::new()),
            calls: vec![ToolCall {
                id: "c1".to_string(),
                function_name: "spec_list".to_string(),
                arguments: json!({}),
                thought_signature: None,
            }],
            calling_turns: 1,
        });
        let lock_env = WorkflowEnv {
            provider: lock_provider.clone(),
            tools,
            base_dir: tmp.path(),
            context_tag: None,
        };
        let lock_stage: Stage<EmptyState, String> = Stage::builder("locking")
            .user_prompt(PromptTemplate::new("audit locking"))
            .output_format(OutputFormat::text())
            .reduce(|_: &mut EmptyState, _: String| {})
            .build();
        let (_outcome, _mutation) = lock_stage
            .execute_isolated(&lock_env, &EmptyState, None)
            .await
            .unwrap();
        {
            let sec_seen = sec_provider.seen.lock().unwrap();
            let lock_seen = lock_provider.seen.lock().unwrap();
            let first = &lock_seen[0];
            // Parallel ToolScope::All stages receive identical tool lists for prompt caching.
            assert_eq!(
                serde_json::to_value(&sec_seen[0].tools).unwrap(),
                serde_json::to_value(&first.tools).unwrap()
            );
            let user_msg = first.messages[0].content.as_deref().unwrap_or("");
            assert!(!user_msg.contains("external_documentation_tools"));

            // Turn 2 received the refusal error for the hallucinated spec_list call.
            let tool_reply = lock_seen[1]
                .messages
                .iter()
                .find(|m| m.role == AiRole::Tool)
                .and_then(|m| m.content.as_deref())
                .unwrap_or("");
            assert!(
                tool_reply.contains("not permitted in stage 'locking'"),
                "expected stage refusal, got {tool_reply:?}"
            );
        }

        // 3. When no documentation source matches the active patch, spec_* declarations are omitted.
        let path_restricted = IndexedSpecCorpus::from_chunks_and_sources(
            vec![SpecChunkRecord {
                chunk_id: "gpu-1".to_string(),
                subsystem: "GPU".to_string(),
                source_file: "gpu.txt".to_string(),
                section_title: "Reg".to_string(),
                page_range: "p.1".to_string(),
                paths: vec!["drivers/gpu/".to_string()],
                symbols: Vec::new(),
                anchors: Vec::new(),
                bridged_files: Vec::new(),
                bridged_symbols: Vec::new(),
                tokens: 10,
                body: "Body".to_string(),
                doc_source: "gpu_only".to_string(),
                is_builtin_note: false,
            }],
            vec![LoadedDocSource {
                name: "gpu_only".to_string(),
                stages: vec!["all".to_string()],
                prompt_hint: None,
                paths: vec!["drivers/gpu/".to_string()],
                is_builtin_note: false,
                skipped_toc_lines: 0,
            }],
        )
        .unwrap();
        let mut unmatched_tb = ToolBox::new(tmp.path().to_path_buf());
        unmatched_tb.set_active_patch_files(vec!["fs/ext4/inode.c".to_string()]);
        unmatched_tb.enable_spec_tools(path_restricted);
        let unmatched_decls: Vec<String> = unmatched_tb
            .get_declarations_for_patch()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(!unmatched_decls.iter().any(|n| n.starts_with("spec_")));
    }
}
