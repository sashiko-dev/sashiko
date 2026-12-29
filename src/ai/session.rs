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

use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

use super::{
    AiErrorClass, AiMessage, AiProvider, AiRequest, AiResponse, AiResponseFormat, AiRole, AiTool,
    AiUsage, ReasoningEffort, ToolCall, classify_ai_error,
};

tokio::task_local! {
    /// Scheduling hint for this generation only. Workers forward it as
    /// IPC metadata, never as model input or part of the cache key.
    pub(crate) static SYSTEM_PREFIX: Option<usize>;
}

/// The unified result of executing an [`LlmSession`].
pub struct SessionResult<T> {
    /// The validated output of the session.
    pub output: T,
    /// The full conversation history.
    pub history: Vec<AiMessage>,
    /// Accumulated token usage statistics.
    pub usage: AiUsage,
}

/// Error returned when an [`LlmSession`] fails, preserving partial conversation
/// history and token usage accumulated before the failure.
#[derive(Debug, Clone)]
pub struct SessionFailure {
    pub message: String,
    pub history: Vec<AiMessage>,
    pub usage: AiUsage,
}

impl std::fmt::Display for SessionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for SessionFailure {}

/// Result of validating a session's final response.
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    /// The response was invalid but can be retried.
    /// Contains a feedback message to append to the LLM prompt.
    #[error("{0}")]
    FormatViolation(String),
    /// A fatal error that cannot be resolved by retrying.
    #[error("{0}")]
    Fatal(String),
    /// The selected response explicitly reports an incomplete review.
    #[error(transparent)]
    NonCompletion(anyhow::Error),
}

/// Action to take upon encountering a provider error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorAction {
    /// Retry the request after appending the feedback message to the prompt history.
    RetryWithFeedback(String),
    /// Abort the session immediately.
    Fail,
}

/// Represents a stateful, task-oriented interaction session with an LLM.
#[async_trait]
pub trait LlmSession: Send {
    /// The final output type returned by the session after validation.
    type Output: Send;

    /// The system prompt guiding the LLM.
    fn system_prompt(&self) -> String;

    /// The initial user prompt.
    fn initial_user_prompt(&self) -> String;

    /// The user prompt to store in history/logs (for space saving).
    /// Defaults to `initial_user_prompt()`.
    fn log_user_prompt(&self) -> String {
        self.initial_user_prompt()
    }

    /// Customizes the validation feedback message.
    fn format_validation_feedback(&self, violation: &str) -> String {
        format!(
            "Previous attempt was rejected: {}. Please correct your output format.",
            violation
        )
    }

    /// Optional list of tools available in this session.
    fn tools(&self) -> Option<Vec<AiTool>> {
        None
    }

    /// Optional temperature override.
    fn temperature(&self) -> Option<f32> {
        None
    }

    /// Optional context tag for logging.
    fn context_tag(&self) -> Option<String> {
        None
    }

    /// Stable workflow name for correlating usage with a conversation.
    fn stage_name(&self) -> Option<&'static str> {
        None
    }

    /// Optional expected response format.
    fn response_format(&self) -> Option<AiResponseFormat> {
        None
    }

    /// Optional reasoning effort override for this session.
    fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        None
    }

    /// Executes a tool call requested by the LLM.
    async fn call_tool(&mut self, name: &str, _args: Value) -> Result<Value> {
        anyhow::bail!("Tool execution not implemented for this session: {}", name)
    }

    /// Executes multiple tool calls requested by the LLM.
    /// Default implementation runs them sequentially and formats errors as tool responses.
    async fn call_tools(&mut self, calls: Vec<ToolCall>) -> Result<Vec<(String, Value)>> {
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            let res = match self.call_tool(&call.function_name, call.arguments).await {
                Ok(val) => val,
                Err(e) => serde_json::json!({
                    "error": e.to_string(),
                }),
            };
            results.push((call.id, res));
        }
        Ok(results)
    }

    /// Validates the final response content.
    fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError>;

    /// Hook to handle provider errors (e.g. safety blocks, malformed tool calls).
    /// `has_active_tools` reflects whether tool declarations were active on the
    /// failed request (false when tools are disabled or stripped on the final turn).
    fn handle_provider_error(
        &mut self,
        error: &anyhow::Error,
        _attempt: usize,
        has_active_tools: bool,
    ) -> ErrorAction {
        let err_str = error.to_string();
        if is_malformed_tool_call_error(&err_str) {
            ErrorAction::RetryWithFeedback(malformed_tool_call_feedback(has_active_tools))
        } else if err_str.contains("RECITATION") || err_str.contains("blocked") {
            ErrorAction::RetryWithFeedback(
                "IMPORTANT: Your previous response was blocked by a recitation filter. \
                 Please do NOT copy large blocks of code verbatim in your response. \
                 Describe changes in prose, or use highly simplified pseudo-code if you must show code structure."
                    .to_string(),
            )
        } else {
            ErrorAction::Fail
        }
    }
}

pub(crate) fn is_malformed_tool_call_error(err_str: &str) -> bool {
    err_str.contains("MALFORMED_FUNCTION_CALL") || err_str.contains("UNEXPECTED_TOOL_CALL")
}

pub(crate) fn malformed_tool_call_feedback(has_tools: bool) -> String {
    if has_tools {
        "IMPORTANT: Your previous tool call was malformed or unexpected and could not be executed. \
         Either respond directly in the required output format without calling tools, or emit a \
         valid tool call matching one of the declared tool schemas."
            .to_string()
    } else {
        "IMPORTANT: No tools are available in this stage. Do NOT attempt to call any tools; \
         respond directly in the required output format using only the provided context."
            .to_string()
    }
}

/// Orchestrates the execution of an [`LlmSession`].
pub struct SessionRunner<'a> {
    provider: &'a dyn AiProvider,
    system_prefix: Option<usize>,
    max_turns: usize,
    max_validation_attempts: usize,
    max_transient_retries: usize,
    max_provider_error_retries: usize,
    on_turn: Option<Box<dyn Fn(usize, usize) + Send + Sync + 'a>>,
}

impl<'a> SessionRunner<'a> {
    /// Creates a new `SessionRunner` with default limits.
    pub fn new(provider: &'a dyn AiProvider) -> Self {
        Self {
            provider,
            system_prefix: None,
            max_turns: 15,
            max_validation_attempts: 3,
            max_transient_retries: 5,
            max_provider_error_retries: 3,
            on_turn: None,
        }
    }

    /// Mark the end of shared instructions in the rendered system prompt.
    pub(crate) fn with_system_prefix(mut self, end: Option<usize>) -> Self {
        self.system_prefix = end;
        self
    }

    /// Configures the maximum validation retries.
    pub fn with_max_validation_attempts(mut self, attempts: usize) -> Self {
        self.max_validation_attempts = attempts;
        self
    }

    /// Configures the maximum conversational turns.
    pub fn with_max_turns(mut self, turns: usize) -> Self {
        self.max_turns = turns;
        self
    }

    /// Configures the maximum transient and rate-limit retries.
    pub fn with_max_transient_retries(mut self, retries: usize) -> Self {
        self.max_transient_retries = retries;
        self
    }

    /// Configures the maximum provider error retries.
    pub fn with_max_provider_error_retries(mut self, retries: usize) -> Self {
        self.max_provider_error_retries = retries;
        self
    }

    /// Configures a turn callback.
    pub fn with_turn_callback<F>(mut self, cb: F) -> Self
    where
        F: Fn(usize, usize) + Send + Sync + 'a,
    {
        self.on_turn = Some(Box::new(cb));
        self
    }

    /// Runs the session to completion. Returns the validated output and conversation history (for logging).
    pub async fn run<S>(&self, session: &mut S) -> Result<SessionResult<S::Output>>
    where
        S: LlmSession,
    {
        // Retain one native conversation through turns and validation retries.
        let stage = session.stage_name();
        let new_conversation = || {
            let id = uuid::Uuid::new_v4();
            if let Some(stage) = stage {
                tracing::debug!(target: "sashiko::ai::usage", "stage_context {}",
                    serde_json::json!({"conversation":id, "stage":stage}));
            }
            id
        };
        let mut conversation_id = new_conversation();
        let agent_tools = self.provider.uses_agent_tools();
        let mut _conversation =
            agent_tools.then(|| super::conversation::Guard::new(self.provider, conversation_id));
        let mut history = vec![AiMessage {
            role: AiRole::User,
            content: Some(session.initial_user_prompt()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }];

        let mut log_history = vec![AiMessage {
            role: AiRole::User,
            content: Some(session.log_user_prompt()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }];

        let mut turns: usize = 0;
        let mut bridge = if agent_tools {
            match session.tools().filter(|tools| !tools.is_empty()) {
                Some(tools) => Some(super::agent_tools::Stage::new(conversation_id, tools).await?),
                None => None,
            }
        } else {
            None
        };
        let mut remaining_calls = self.max_turns.saturating_sub(1);
        let mut validation_attempts = 0;
        // Requests whose answers were rejected, forgotten only if the stage
        // gives up.
        let mut rejected: Vec<AiRequest> = Vec::new();
        let mut transient_retries: usize = 0;
        let mut provider_error_retries = 0;
        let mut pushed_final_turn_prompt = false;
        let mut total_usage = AiUsage {
            cached_tokens: Some(0),
            ..Default::default()
        };

        let make_failure =
            |message: String, history: Vec<AiMessage>, usage: &AiUsage| -> anyhow::Error {
                anyhow::Error::new(SessionFailure {
                    message,
                    history,
                    usage: usage.clone(),
                })
            };

        loop {
            turns = turns.saturating_add(1);
            if turns > self.max_turns {
                return Err(make_failure(
                    format!("Session exceeded max turns limit ({})", self.max_turns),
                    log_history,
                    &total_usage,
                ));
            }
            if let Some(ref cb) = self.on_turn {
                cb(turns, self.max_turns);
            }

            let is_final_turn = turns == self.max_turns;
            if is_final_turn && turns > 1 && !pushed_final_turn_prompt {
                pushed_final_turn_prompt = true;
                let final_prompt = AiMessage {
                    role: AiRole::User,
                    content: Some(
                        "TURN BUDGET EXHAUSTED: You have reached the maximum allowed investigation turns. Do NOT call any tools. Synthesize your final JSON verdict now based on the evidence gathered so far."
                            .to_string(),
                    ),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: None,
                };
                history.push(final_prompt.clone());
                log_history.push(final_prompt);
            }

            let tools = if is_final_turn || (agent_tools && remaining_calls == 0) {
                None
            } else {
                session.tools()
            };

            let request = AiRequest {
                system: Some(session.system_prompt()),
                messages: history.clone(),
                tools,
                temperature: session.temperature(),
                response_format: session.response_format(),
                context_tag: session.context_tag(),
                reasoning_effort: session.reasoning_effort(),
                conversation_id: Some(conversation_id),
            };

            // Kept so that a rejected answer can be forgotten below.
            let sent = request.clone();
            let generation =
                SYSTEM_PREFIX.scope(self.system_prefix, self.provider.generate_content(request));
            let result = if let Some(bridge) = bridge.as_mut() {
                let first = history.len();
                let mut disabled = 0;
                let remaining = if sent.tools.as_ref().is_some_and(|tools| !tools.is_empty()) {
                    &mut remaining_calls
                } else {
                    &mut disabled
                };
                let result = bridge
                    .generate(
                        conversation_id,
                        session,
                        remaining,
                        &mut history,
                        self.provider.reports_agent_tool_usage(),
                        generation,
                    )
                    .await;
                log_history.extend_from_slice(&history[first..]);
                result
            } else {
                generation.await
            };
            if agent_tools && let Err(error) = &result {
                tracing::trace!(target: "sashiko::ai::acp_events", %conversation_id,
                    class = ?classify_ai_error(error), transient_retries, limit = self.max_transient_retries,
                    "acp_event generation failed");
            }
            let resp = match result {
                Ok(r) => r,
                Err(e) => match classify_ai_error(&e) {
                    AiErrorClass::RetrySession if agent_tools => {
                        turns = turns.saturating_sub(1);
                        continue;
                    }
                    AiErrorClass::RateLimit { retry_after }
                    | AiErrorClass::Transient { retry_after } => {
                        transient_retries = transient_retries.saturating_add(1);
                        if transient_retries > self.max_transient_retries {
                            return Err(make_failure(
                                format!(
                                    "Session failed after {} transient/rate-limit errors. Last error: {}",
                                    self.max_transient_retries, e
                                ),
                                log_history,
                                &total_usage,
                            ));
                        }
                        tracing::warn!(
                            "API error ({}), pausing for {:?} before retry (attempt {}/{})...",
                            e,
                            retry_after,
                            transient_retries,
                            self.max_transient_retries
                        );
                        tokio::time::sleep(retry_after).await;
                        turns = turns.saturating_sub(1);
                        continue;
                    }
                    AiErrorClass::Fatal | AiErrorClass::RetrySession => {
                        let has_active_tools = sent.tools.as_ref().is_some_and(|t| !t.is_empty());
                        let action = if super::codex_cli::is_incomplete_error(&e) {
                            ErrorAction::Fail
                        } else {
                            session.handle_provider_error(
                                &e,
                                provider_error_retries,
                                has_active_tools,
                            )
                        };
                        match action {
                            ErrorAction::RetryWithFeedback(feedback) => {
                                provider_error_retries = provider_error_retries.saturating_add(1);
                                if provider_error_retries > self.max_provider_error_retries {
                                    for request in &rejected {
                                        self.provider.forget(request).await;
                                    }
                                    return Err(make_failure(
                                        format!(
                                            "Session failed after {} provider error retries. Last error: {}",
                                            self.max_provider_error_retries, e
                                        ),
                                        log_history,
                                        &total_usage,
                                    ));
                                }
                                // A corrected retry is explicitly requested
                                // by the owner. Close the failed actor and use
                                // a new ID, so a daemon close cannot cancel
                                // the replacement's requests.
                                if agent_tools {
                                    conversation_id = new_conversation();
                                    _conversation = Some(super::conversation::Guard::new(
                                        self.provider,
                                        conversation_id,
                                    ));
                                }
                                let msg = AiMessage {
                                    role: AiRole::User,
                                    content: Some(feedback.clone()),
                                    thought: None,
                                    thought_signature: None,
                                    tool_calls: None,
                                    tool_call_id: None,
                                };
                                history.push(msg.clone());
                                log_history.push(msg);
                                turns = turns.saturating_sub(1);
                                continue;
                            }
                            ErrorAction::Fail => {
                                for request in &rejected {
                                    self.provider.forget(request).await;
                                }
                                let message = e.to_string();
                                return Err(e.context(SessionFailure {
                                    message,
                                    history: log_history,
                                    usage: total_usage,
                                }));
                            }
                        }
                    }
                },
            };

            if let Some(usage) = &resp.usage {
                total_usage.accumulate(usage);
            }

            if resp.truncated {
                // Giving up, as when the answers are rejected below: forget
                // this cut-off answer and any the stage rejected before it, so
                // that a retry asks the model again.
                for request in rejected.iter().chain(std::iter::once(&sent)) {
                    self.provider.forget(request).await;
                }
                return Err(make_failure(
                    "LLM output was truncated by provider (e.g. hit max tokens)".to_string(),
                    log_history,
                    &total_usage,
                ));
            }

            let assistant_msg = resp.to_assistant_message();
            history.push(assistant_msg.clone());
            log_history.push(assistant_msg);

            if agent_tools {
                let checkpoint = super::conversation::Checkpoint::new(&sent, &history)?;
                if let Err(error) = self.provider.checkpoint_conversation(checkpoint).await {
                    return Err(make_failure(
                        format!("Native conversation checkpoint failed: {error:#}"),
                        log_history,
                        &total_usage,
                    ));
                }
            }

            // Handle Tool Calls
            if let Some(tool_calls) = &resp.tool_calls
                && !tool_calls.is_empty()
            {
                if is_final_turn {
                    tracing::warn!(
                        "Model emitted tool calls on final turn; ignoring tools to force validation."
                    );
                } else {
                    let results = match session.call_tools(tool_calls.clone()).await {
                        Ok(r) => r,
                        Err(e) => {
                            let message = e.to_string();
                            return Err(e.context(SessionFailure {
                                message,
                                history: log_history,
                                usage: total_usage,
                            }));
                        }
                    };
                    for (call_id, result) in results {
                        let content = match result {
                            Value::String(s) => s,
                            mut other => {
                                // Restore pre-ACP key order before this becomes opaque message text.
                                other.sort_all_objects();
                                other.to_string()
                            }
                        };
                        let tool_msg = AiMessage {
                            role: AiRole::Tool,
                            content: Some(content),
                            thought: None,
                            thought_signature: None,
                            tool_calls: None,
                            tool_call_id: Some(call_id),
                        };
                        history.push(tool_msg.clone());
                        log_history.push(tool_msg);
                    }
                    continue; // Loop again to feed tool results back to LLM
                }
            }

            // No tool calls: validate response
            match session.validate(&resp) {
                Result::Ok(output) => {
                    return Ok(SessionResult {
                        output,
                        history: log_history,
                        usage: total_usage,
                    });
                }
                Result::Err(ValidationError::FormatViolation(violation)) => {
                    crate::metrics::inc_ai_error(crate::metrics::AiErrorKind::FormatViolation);
                    rejected.push(sent);
                    validation_attempts += 1;
                    if agent_tools {
                        tracing::trace!(target: "sashiko::ai::acp_events", %conversation_id,
                            validation_attempts, limit = self.max_validation_attempts, "acp_event validation failed");
                    }
                    if validation_attempts >= self.max_validation_attempts {
                        // Giving up: forget the rejected answers, or a
                        // retry would be handed them and fail the same way.
                        for request in &rejected {
                            self.provider.forget(request).await;
                        }
                        return Err(make_failure(
                            format!(
                                "Failed to generate valid response after {} validation attempts. Last violation: {}",
                                self.max_validation_attempts, violation
                            ),
                            log_history,
                            &total_usage,
                        ));
                    }
                    let feedback = session.format_validation_feedback(&violation);
                    let msg = AiMessage {
                        role: AiRole::User,
                        content: Some(feedback),
                        thought: None,
                        thought_signature: None,
                        tool_calls: None,
                        tool_call_id: None,
                    };
                    history.push(msg.clone());
                    log_history.push(msg);
                    turns = turns.saturating_sub(1);
                }
                Result::Err(ValidationError::Fatal(err)) => {
                    return Err(make_failure(
                        format!("Fatal validation error: {}", err),
                        log_history,
                        &total_usage,
                    ));
                }
                Result::Err(ValidationError::NonCompletion(err)) => {
                    // The provider may have cached this turn before the stage
                    // selected the JSON object. Keep the terminal cause across
                    // worker IPC just as for a whole-response failure.
                    for request in rejected.iter().chain(std::iter::once(&sent)) {
                        self.provider.forget(request).await;
                    }
                    let message = err.to_string();
                    return Err(err.context(SessionFailure {
                        message,
                        history: log_history,
                        usage: total_usage,
                    }));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::ProviderCapabilities;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct MockProvider {
        responses: Mutex<VecDeque<AiResponse>>,
        forgotten: Mutex<Vec<AiRequest>>,
    }

    impl MockProvider {
        fn new(responses: Vec<AiResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                forgotten: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl AiProvider for MockProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            let mut q = self.responses.lock().unwrap();
            q.pop_front()
                .ok_or_else(|| anyhow::anyhow!("No more mock responses"))
        }

        async fn forget(&self, request: &AiRequest) {
            self.forgotten.lock().unwrap().push(request.clone());
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "mock".to_string(),
                context_window_size: 4096,
            }
        }
    }

    struct DummySession;

    #[async_trait]
    impl LlmSession for DummySession {
        type Output = String;

        fn system_prompt(&self) -> String {
            "system".to_string()
        }

        fn initial_user_prompt(&self) -> String {
            "initial prompt".to_string()
        }

        async fn call_tool(&mut self, name: &str, _args: Value) -> Result<Value> {
            if name == "fail" {
                anyhow::bail!("Tool execution failed");
            }
            if name == "nested_json" {
                return Ok(serde_json::json!({"z":1,"a":[{"y":2,"b":3}]}));
            }
            if name == "plain_text" {
                return Ok(Value::String(
                    "1: int main(void) {\n2:     return 0;\n3: }".to_string(),
                ));
            }
            Ok(serde_json::json!({"result": "success"}))
        }

        fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
            Ok(response.content.clone().unwrap_or_default())
        }
    }

    /// Answers from a script and records each request's conversation ID.
    struct RecordingProvider {
        responses: Mutex<VecDeque<AiResponse>>,
        conversation_ids: Mutex<Vec<Option<uuid::Uuid>>>,
    }

    impl RecordingProvider {
        fn new(responses: Vec<AiResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                conversation_ids: Mutex::new(Vec::new()),
            }
        }

        fn conversation_ids(&self) -> Vec<Option<uuid::Uuid>> {
            self.conversation_ids.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AiProvider for RecordingProvider {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.conversation_ids
                .lock()
                .unwrap()
                .push(request.conversation_id);
            // An empty script answers every request with the same text.
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| text_response("done")))
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "recording".to_string(),
                context_window_size: 4096,
            }
        }
    }

    fn text_response(content: &str) -> AiResponse {
        AiResponse {
            content: Some(content.to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            usage: None,
            truncated: false,
        }
    }

    /// Rejects every answer other than "valid", forcing a validation retry.
    struct StrictSession;

    #[async_trait]
    impl LlmSession for StrictSession {
        type Output = String;

        fn stage_name(&self) -> Option<&'static str> {
            Some("strict")
        }

        fn system_prompt(&self) -> String {
            "system".to_string()
        }

        fn initial_user_prompt(&self) -> String {
            "initial prompt".to_string()
        }

        async fn call_tool(&mut self, _name: &str, _args: Value) -> Result<Value> {
            Ok(serde_json::json!({"result": "success"}))
        }

        fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
            match response.content.as_deref() {
                Some("valid") => Ok("valid".to_string()),
                _ => Err(ValidationError::FormatViolation("not valid".to_string())),
            }
        }
    }

    struct TerminalErrorProvider {
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl AiProvider for TerminalErrorProvider {
        async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
            *self.calls.lock().unwrap() += 1;
            Err(crate::ai::RemoteAiError {
                message: "Review blocked: MALFORMED_FUNCTION_CALL".into(),
                class: AiErrorClass::Fatal,
                terminal_non_completion: true,
            }
            .into())
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "terminal-error".into(),
                context_window_size: 4096,
            }
        }
    }

    struct RetryAllErrorsSession;

    #[async_trait]
    impl LlmSession for RetryAllErrorsSession {
        type Output = Value;

        fn system_prompt(&self) -> String {
            "system".into()
        }

        fn initial_user_prompt(&self) -> String {
            "initial prompt".into()
        }

        async fn call_tool(&mut self, _name: &str, _args: Value) -> Result<Value> {
            Ok(Value::Null)
        }

        fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
            crate::workflow::output::parse_session_json(response.content.as_deref().unwrap_or(""))
        }

        fn handle_provider_error(
            &mut self,
            _error: &anyhow::Error,
            _attempt: usize,
            _has_active_tools: bool,
        ) -> ErrorAction {
            ErrorAction::RetryWithFeedback("retry".into())
        }
    }

    #[tokio::test]
    async fn selected_non_completion_evicts_rejected_turns_without_retrying() {
        let provider = MockProvider::new(vec![
            text_response("invalid JSON"),
            text_response(
                r#"Result: {"findings":[],"sashiko_completed":false,"reason":"Missing context."}"#,
            ),
            text_response("{}"),
        ]);
        let error = SessionRunner::new(&provider)
            .run(&mut RetryAllErrorsSession)
            .await
            .err()
            .expect("the selected failure must end the review");
        assert!(error.to_string().contains("Missing context."));
        assert!(error.is::<SessionFailure>());
        assert!(crate::ai::is_non_retryable_review_error(&error));
        assert!(crate::ai::codex_cli::is_incomplete_error(&error));
        assert_eq!(provider.responses.lock().unwrap().len(), 1);
        assert_eq!(provider.forgotten.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn terminal_non_completion_skips_session_error_hook() {
        let provider = TerminalErrorProvider {
            calls: Mutex::new(0),
        };
        let error = SessionRunner::new(&provider)
            .run(&mut RetryAllErrorsSession)
            .await
            .err()
            .expect("terminal errors stop the session");
        assert!(error.to_string().contains("Review blocked"));
        assert_eq!(*provider.calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn test_session_runner_keeps_one_conversation_id_across_turns_and_retries() {
        let tool_turn = AiResponse {
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                function_name: "read_file".to_string(),
                arguments: serde_json::json!({}),
                thought_signature: None,
            }]),
            ..text_response("")
        };
        let provider = RecordingProvider::new(vec![
            tool_turn,
            text_response("rejected"),
            text_response("valid"),
        ]);

        let result = SessionRunner::new(&provider)
            .run(&mut StrictSession)
            .await
            .unwrap();
        assert_eq!(result.output, "valid");

        let ids = provider.conversation_ids();
        assert_eq!(ids.len(), 3, "tool turn, rejected answer, retry");
        assert!(ids[0].is_some(), "the runner assigns an ID");
        assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn session_usage_preserves_reasoning_and_reported_totals_on_success_and_failure() {
        let response = |content: &str, reasoning, truncated| AiResponse {
            usage: Some(AiUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 17,
                cached_tokens: Some(4),
                reasoning_tokens: Some(reasoning),
            }),
            truncated,
            ..text_response(content)
        };
        for final_answer in ["valid", "invalid", "truncated"] {
            let provider = RecordingProvider::new(vec![
                response("rejected", 2, false),
                response(final_answer, 3, final_answer == "truncated"),
            ]);
            let result = SessionRunner::new(&provider)
                .with_max_validation_attempts(2)
                .run(&mut StrictSession)
                .await;
            let usage = match result {
                Ok(result) => {
                    assert_eq!(final_answer, "valid");
                    result.usage
                }
                Err(error) => {
                    assert_ne!(final_answer, "valid");
                    error
                        .downcast_ref::<SessionFailure>()
                        .unwrap()
                        .usage
                        .clone()
                }
            };
            assert_eq!(usage.prompt_tokens, 20);
            assert_eq!(usage.completion_tokens, 10);
            assert_eq!(usage.total_tokens, 34);
            assert_eq!(usage.cached_tokens, Some(8));
            assert_eq!(usage.reasoning_tokens, Some(5));
        }
    }

    #[tokio::test]
    async fn feedback_retry_traces_both_conversations_for_the_same_stage() -> Result<()> {
        use tracing::instrument::WithSubscriber;

        struct RetryOnce(RecordingProvider);
        #[async_trait]
        impl AiProvider for RetryOnce {
            fn uses_agent_tools(&self) -> bool {
                true
            }
            fn get_capabilities(&self) -> ProviderCapabilities {
                self.0.get_capabilities()
            }
            async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
                let response = self.0.generate_content(request).await?;
                if self.0.conversation_ids().len() == 1 {
                    anyhow::bail!("MALFORMED_FUNCTION_CALL");
                }
                Ok(response)
            }
        }

        // Parallel sessions share the stage_context callsite. Keep interest
        // per dispatch even if a thread without a subscriber gets there first.
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let log = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("sashiko::ai::usage=debug")
            .with_ansi(false)
            .with_writer(log.reopen()?)
            .finish();
        let provider = RetryOnce(RecordingProvider::new(vec![text_response("valid"); 2]));
        SessionRunner::new(&provider)
            .run(&mut StrictSession)
            .with_subscriber(subscriber)
            .await?;

        let ids = provider.0.conversation_ids();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        let contexts = std::fs::read_to_string(log.path())?
            .lines()
            .filter_map(|line| line.split_once("stage_context "))
            .map(|(_, json)| serde_json::from_str::<Value>(json))
            .collect::<serde_json::Result<Vec<_>>>()?;
        assert_eq!(
            contexts,
            ids.iter()
                .map(|id| serde_json::json!({"conversation":id, "stage":"strict"}))
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_backoff_does_not_sleep_again_or_use_session_retries() {
        struct BackedOff(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl AiProvider for BackedOff {
            fn uses_agent_tools(&self) -> bool {
                true
            }
            fn get_capabilities(&self) -> ProviderCapabilities {
                RecordingProvider::new(vec![]).get_capabilities()
            }
            async fn generate_content(&self, _: AiRequest) -> Result<AiResponse> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6 {
                    return Err(crate::ai::RemoteAiError {
                        message: "already waited".into(),
                        class: AiErrorClass::RetrySession,
                        terminal_non_completion: false,
                    }
                    .into());
                }
                Ok(text_response("valid"))
            }
        }
        let provider = BackedOff(Default::default());
        let start = tokio::time::Instant::now();
        let result = SessionRunner::new(&provider)
            .with_max_transient_retries(0)
            .run(&mut StrictSession)
            .await
            .unwrap();
        assert_eq!(result.output, "valid");
        assert!(start.elapsed().is_zero());
    }

    /// Waits until two requests arrive before answering either.
    /// This ensures the test runs both sessions at the same time.
    struct RendezvousProvider {
        barrier: tokio::sync::Barrier,
        recorder: RecordingProvider,
    }

    #[async_trait]
    impl AiProvider for RendezvousProvider {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            self.barrier.wait().await;
            self.recorder.generate_content(request).await
        }

        fn get_capabilities(&self) -> ProviderCapabilities {
            self.recorder.get_capabilities()
        }
    }

    #[tokio::test]
    async fn test_session_runner_gives_overlapping_conversations_their_own_ids() {
        let provider = RendezvousProvider {
            barrier: tokio::sync::Barrier::new(2),
            recorder: RecordingProvider::new(Vec::new()),
        };
        let runner = SessionRunner::new(&provider);
        let (mut first, mut second) = (DummySession, DummySession);

        // Both requests must reach the barrier before either can continue.
        // If the sessions run one after the other, the test times out.
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(runner.run(&mut first), runner.run(&mut second))
        })
        .await
        .expect("both sessions are in flight at once");
        a.unwrap();
        b.unwrap();

        let ids = provider.recorder.conversation_ids();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(Option::is_some));
        assert_ne!(ids[0], ids[1]);
    }

    #[tokio::test]
    async fn test_call_tools_captures_errors_as_json() {
        let mut session = DummySession;
        let calls = vec![
            ToolCall {
                id: "call_1".to_string(),
                function_name: "ok_tool".to_string(),
                arguments: serde_json::json!({}),
                thought_signature: None,
            },
            ToolCall {
                id: "call_2".to_string(),
                function_name: "fail".to_string(),
                arguments: serde_json::json!({}),
                thought_signature: None,
            },
        ];

        let results = session.call_tools(calls).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "call_1");
        assert_eq!(results[0].1, serde_json::json!({"result": "success"}));
        assert_eq!(results[1].0, "call_2");
        assert_eq!(
            results[1].1,
            serde_json::json!({"error": "Tool execution failed"})
        );
    }

    #[tokio::test]
    async fn test_session_runner_survives_tool_error() {
        let responses = vec![
            AiResponse {
                content: None,
                thought: None,
                thought_signature: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_err".to_string(),
                    function_name: "fail".to_string(),
                    arguments: serde_json::json!({}),
                    thought_signature: None,
                }]),
                usage: None,
                truncated: false,
            },
            AiResponse {
                content: Some("Recovered after tool error".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            },
        ];

        let provider = MockProvider::new(responses);
        let runner = SessionRunner::new(&provider);
        let mut session = DummySession;

        let res = runner.run(&mut session).await.unwrap();
        assert_eq!(res.output, "Recovered after tool error");

        // Verify history contains the error response for the tool
        let tool_msg = res.history.iter().find(|m| m.role == AiRole::Tool).unwrap();
        assert_eq!(tool_msg.tool_call_id, Some("call_err".to_string()));
        assert!(
            tool_msg
                .content
                .as_ref()
                .unwrap()
                .contains("Tool execution failed")
        );
    }

    #[tokio::test]
    async fn tool_messages_keep_plain_text_and_sort_nested_json() {
        let responses = vec![
            AiResponse {
                content: None,
                thought: None,
                thought_signature: None,
                tool_calls: Some(vec![
                    ToolCall {
                        id: "nested".into(),
                        function_name: "nested_json".into(),
                        arguments: serde_json::json!({}),
                        thought_signature: None,
                    },
                    ToolCall {
                        id: "call_txt".to_string(),
                        function_name: "plain_text".to_string(),
                        arguments: serde_json::json!({}),
                        thought_signature: None,
                    },
                ]),
                usage: None,
                truncated: false,
            },
            AiResponse {
                content: Some("Done".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            },
        ];

        let provider = MockProvider::new(responses);
        let runner = SessionRunner::new(&provider);
        let mut session = DummySession;

        let res = runner.run(&mut session).await.unwrap();
        let mut tools = res.history.iter().filter(|m| m.role == AiRole::Tool);
        assert_eq!(
            tools.next().unwrap().content.as_deref(),
            Some(r#"{"a":[{"b":3,"y":2}],"z":1}"#)
        );
        assert_eq!(
            tools.next().unwrap().content.as_deref(),
            Some("1: int main(void) {\n2:     return 0;\n3: }")
        );
    }

    #[tokio::test]
    async fn test_session_runner_forces_synthesis_on_max_turns() {
        let responses = vec![
            // Turn 1: tool call
            AiResponse {
                content: None,
                thought: None,
                thought_signature: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    function_name: "ok_tool".to_string(),
                    arguments: serde_json::json!({}),
                    thought_signature: None,
                }]),
                usage: None,
                truncated: false,
            },
            // Turn 2 (max turns): synthesized output
            AiResponse {
                content: Some("Final synthesized verdict".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            },
        ];

        let provider = MockProvider::new(responses);
        let runner = SessionRunner::new(&provider).with_max_turns(2);
        let mut session = DummySession;

        let res = runner.run(&mut session).await.unwrap();
        assert_eq!(res.output, "Final synthesized verdict");

        // Verify history contains the budget exhausted user message
        let exhausted_msg = res.history.iter().find(|m| {
            m.role == AiRole::User
                && m.content
                    .as_deref()
                    .unwrap_or("")
                    .contains("TURN BUDGET EXHAUSTED")
        });
        assert!(exhausted_msg.is_some());
    }

    #[tokio::test]
    async fn test_session_runner_recovers_from_unexpected_tool_call_on_final_turn_without_duplicate_budget_prompt()
     {
        struct FinalTurnMalformedProvider {
            calls: std::sync::Mutex<usize>,
        }

        #[async_trait]
        impl AiProvider for FinalTurnMalformedProvider {
            async fn generate_content(&self, _request: AiRequest) -> Result<AiResponse> {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                match *calls {
                    1 => Ok(AiResponse {
                        content: None,
                        thought: None,
                        thought_signature: None,
                        tool_calls: Some(vec![ToolCall {
                            id: "call_1".to_string(),
                            function_name: "ok_tool".to_string(),
                            arguments: serde_json::json!({}),
                            thought_signature: None,
                        }]),
                        usage: None,
                        truncated: false,
                    }),
                    2 => anyhow::bail!(
                        "Gemini candidate failed tool call (finish reason: UNEXPECTED_TOOL_CALL)"
                    ),
                    _ => Ok(AiResponse {
                        content: Some("Recovered final verdict".to_string()),
                        thought: None,
                        thought_signature: None,
                        tool_calls: None,
                        usage: None,
                        truncated: false,
                    }),
                }
            }

            fn get_capabilities(&self) -> super::super::ProviderCapabilities {
                super::super::ProviderCapabilities {
                    model_name: "mock".to_string(),
                    context_window_size: 100_000,
                }
            }
        }

        let provider = FinalTurnMalformedProvider {
            calls: std::sync::Mutex::new(0),
        };
        let runner = SessionRunner::new(&provider).with_max_turns(2);

        struct ToolEnabledSession;
        #[async_trait]
        impl LlmSession for ToolEnabledSession {
            type Output = String;

            fn system_prompt(&self) -> String {
                "sys".to_string()
            }

            fn initial_user_prompt(&self) -> String {
                "user".to_string()
            }

            fn tools(&self) -> Option<Vec<AiTool>> {
                Some(vec![AiTool {
                    name: "ok_tool".to_string(),
                    description: "ok".to_string(),
                    parameters: serde_json::json!({"type": "object", "properties": {}}),
                }])
            }

            async fn call_tool(&mut self, _name: &str, _args: Value) -> Result<Value> {
                Ok(serde_json::json!({"result": "success"}))
            }

            fn validate(&mut self, response: &AiResponse) -> Result<Self::Output, ValidationError> {
                Ok(response.content.clone().unwrap_or_default())
            }
        }

        let mut session = ToolEnabledSession;

        let res = runner.run(&mut session).await.unwrap();
        assert_eq!(res.output, "Recovered final verdict");

        let exhausted_count = res
            .history
            .iter()
            .filter(|m| {
                m.role == AiRole::User
                    && m.content
                        .as_deref()
                        .unwrap_or("")
                        .contains("TURN BUDGET EXHAUSTED")
            })
            .count();
        assert_eq!(
            exhausted_count, 1,
            "final-turn retry must not duplicate TURN BUDGET EXHAUSTED prompt"
        );
        let feedback_has_no_tools = res.history.iter().any(|m| {
            m.role == AiRole::User
                && m.content
                    .as_deref()
                    .unwrap_or("")
                    .contains("No tools are available in this stage")
        });
        assert!(
            feedback_has_no_tools,
            "final-turn retry after tools are stripped must instruct model not to call tools"
        );
    }
}
