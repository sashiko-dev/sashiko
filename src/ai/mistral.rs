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

//! Mistral AI chat completions provider (`provider = "mistral"`).
//!
//! Mistral's API is close to the OpenAI one, but not close enough for the
//! generic compatible client: replies carry the assistant text as an array of
//! typed content blocks, where the chain of thought arrives as `thinking`
//! blocks next to `text` blocks instead of a `reasoning_content` string. This
//! provider speaks that shape natively, mapping `thinking` blocks to the
//! response `thought` and joining `text` blocks into the content. A chain of
//! thought kept in the conversation travels back on the next assistant turn
//! as a `thinking` block, so multi-round tool use stays stateful for
//! reasoning models.

use crate::ai::{
    AiErrorClass, AiProvider, AiRequest, AiResponse, AiResponseFormat, AiRole, AiUsage,
    ClassifyAiError, ProviderCapabilities, ToolCall, classify_status_code,
};
use crate::settings::MistralSettings;
use crate::utils::redact_secret;
use anyhow::Result;
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;

/// Completion token cap when `[ai.mistral] max_tokens` is unset. Reasoning
/// tokens are billed against it, so it leaves room for both the thinking and
/// the answer.
pub(crate) const DEFAULT_MAX_TOKENS: u32 = 32768;

#[derive(Debug, Serialize)]
pub struct MistralRequest {
    pub model: String,
    pub messages: Vec<MistralMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<MistralTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<Value>,
    /// Names the cache that holds this request's shared prompt prefix.
    /// Mistral's prompt caching is routed by this key: requests carrying
    /// the same key land where their prefix is already resident, and the
    /// cached prefix bills at 10% of the input price instead of full
    /// price on every tool round and every run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
}

/// One message of a request. Content is either a plain string — every role
/// accepts it, including an assistant turn that also names tool calls, and
/// the absent form fits an assistant turn that only calls tools — or typed
/// content blocks, which is how an assistant turn re-emits a chain of
/// thought the conversation kept.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MistralMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<MistralRequestContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<MistralToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl MistralMessage {
    /// The message's string content, creating an empty one when absent.
    /// Only the roles that always carry plain text are appended to, so a
    /// block-form message reports no text rather than being overwritten.
    fn text_or_default_mut(&mut self) -> Option<&mut String> {
        match self
            .content
            .get_or_insert_with(|| MistralRequestContent::Text(String::new()))
        {
            MistralRequestContent::Text(text) => Some(text),
            MistralRequestContent::Blocks(_) => None,
        }
    }
}

/// A request message's content: the plain string every role accepts, or the
/// typed blocks an assistant turn uses to carry a chain of thought.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum MistralRequestContent {
    Text(String),
    Blocks(Vec<MistralRequestBlock>),
}

impl From<String> for MistralRequestContent {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

/// A request-side content block. Only the two shapes the chat completions
/// schema validates for assistant messages are produced: `text` and
/// `thinking` (whose nested chunks carry the chain of thought).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct MistralRequestBlock {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Vec<MistralRequestThinkingPart>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct MistralRequestThinkingPart {
    #[serde(rename = "type")]
    part_type: String,
    text: String,
}

/// Builds an assistant turn's content. A kept chain of thought is re-emitted
/// as a `thinking` block ahead of the answer text, keeping reasoning models
/// stateful across tool rounds; a turn without one stays a plain string, and
/// a turn that only calls tools stays absent.
fn assistant_content(
    content: Option<String>,
    thought: Option<String>,
) -> Option<MistralRequestContent> {
    let thought = thought.filter(|t| !t.trim().is_empty());
    let text = content.filter(|c| !c.is_empty());
    match (thought, text) {
        (None, None) => None,
        (None, text) => text.map(MistralRequestContent::Text),
        (Some(thought), text) => {
            let mut blocks = vec![MistralRequestBlock {
                block_type: "thinking".to_string(),
                text: None,
                thinking: Some(vec![MistralRequestThinkingPart {
                    part_type: "text".to_string(),
                    text: thought,
                }]),
            }];
            if let Some(text) = text {
                blocks.push(MistralRequestBlock {
                    block_type: "text".to_string(),
                    text: Some(text),
                    thinking: None,
                });
            }
            Some(MistralRequestContent::Blocks(blocks))
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MistralToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: MistralToolCallFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MistralToolCallFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MistralTool {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: MistralFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MistralFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Deserialize)]
pub struct MistralResponse {
    pub choices: Vec<MistralChoice>,
    /// Null or an unexpected shape costs the accounting, not the
    /// completion: lenient_option maps both to None.
    #[serde(default, deserialize_with = "crate::ai::openai_common::lenient_option")]
    pub usage: Option<MistralUsage>,
}

#[derive(Debug, Deserialize)]
pub struct MistralChoice {
    #[serde(default)]
    pub index: u32,
    pub message: MistralResponseMessage,
    pub finish_reason: String,
}

/// The assistant turn as the reply carries it. The content is either a plain
/// string (a reply produced without thinking), typed content blocks, or null
/// (a turn that only calls tools).
#[derive(Debug, Deserialize)]
pub struct MistralResponseMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Option<MistralContent>,
    #[serde(default)]
    pub tool_calls: Option<Vec<MistralToolCall>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum MistralContent {
    Text(String),
    Blocks(Vec<MistralBlock>),
    /// A shape this provider does not know. Kept so a new block kind costs a
    /// lost fragment rather than a lost completion. `IgnoredAny` matches any
    /// non-null shape: a unit variant would only ever match JSON null, which
    /// `Option<MistralContent>` already consumes, and an unrecognized shape
    /// would then fail the whole reply decode.
    Other(serde::de::IgnoredAny),
}

/// One element of a content-block array. A block the provider does not
/// recognize - a missing `type`, or an unexpected `text`/`thinking` shape -
/// is dropped individually instead of failing the whole array and losing
/// every valid block in the reply. `IgnoredAny` matches any shape.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum MistralBlock {
    Known(MistralBlockFields),
    Other(serde::de::IgnoredAny),
}

#[derive(Debug, Clone, Deserialize)]
pub struct MistralBlockFields {
    #[serde(rename = "type")]
    pub block_type: String,
    /// Text of a `text` block.
    #[serde(default)]
    pub text: Option<String>,
    /// Nested text chunks of a `thinking` block.
    #[serde(default)]
    pub thinking: Option<Vec<MistralThinkingPart>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MistralThinkingPart {
    #[serde(default)]
    pub text: Option<String>,
}

/// Every field defaults, and the object itself defaults on the response: the
/// counts are accounting, and losing them costs less than losing a
/// completion that arrived intact.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MistralUsage {
    #[serde(default)]
    pub prompt_tokens: u32,
    #[serde(default)]
    pub completion_tokens: u32,
    #[serde(default)]
    pub total_tokens: u32,
    /// Absent when nothing was served from the prompt cache; a shape the
    /// struct does not model is dropped rather than failing the reply.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::ai::openai_common::lenient_option"
    )]
    pub prompt_tokens_details: Option<MistralPromptTokensDetails>,
    /// Reasoning tokens, for the log line only: they already count toward
    /// `completion_tokens`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::ai::openai_common::lenient_option"
    )]
    pub completion_tokens_details: Option<MistralCompletionTokensDetails>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MistralPromptTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MistralCompletionTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum MistralError {
    #[error("Rate limit exceeded, retry after {0:?}")]
    RateLimitExceeded(Duration),
    #[error("Transient error: {1}, retry after {0:?}")]
    TransientError(Duration, String),
    #[error("Permanent transport error: {0}")]
    PermanentError(String),
    #[error("Authentication error: {0}")]
    AuthenticationError(String),
    #[error("API error {0}: {1}")]
    ApiError(reqwest::StatusCode, String),
}

impl ClassifyAiError for MistralError {
    fn ai_error_class(&self) -> AiErrorClass {
        match self {
            MistralError::RateLimitExceeded(retry_after) => AiErrorClass::RateLimit {
                retry_after: *retry_after,
            },
            MistralError::TransientError(retry_after, _) => AiErrorClass::Transient {
                retry_after: *retry_after,
            },
            // Retrying cannot fix a builder or redirect failure.
            MistralError::PermanentError(_) => AiErrorClass::Fatal,
            MistralError::AuthenticationError(_) => AiErrorClass::Fatal,
            MistralError::ApiError(status, _) => {
                classify_status_code(*status).unwrap_or(AiErrorClass::Fatal)
            }
        }
    }
}

pub struct MistralClient {
    model: String,
    base_url: String,
    context_window_size: usize,
    max_tokens: u32,
    /// Sent as `reasoning_effort` when a stage does not specify one.
    effort: Option<String>,
    /// Whether requests carry a stable `prompt_cache_key`. Without one,
    /// Mistral routes requests without regard to the prompt cache, and a
    /// review's repeated prefixes are re-billed at full input price on
    /// every tool round.
    prompt_caching: bool,
    client: Client,
}

impl MistralClient {
    pub const DEFAULT_BASE_URL: &'static str = "https://api.mistral.ai/v1/chat/completions";

    pub fn new(
        model: String,
        settings: Option<&MistralSettings>,
        api_timeout_secs: u64,
    ) -> Result<Self> {
        let api_key = Self::resolve_api_key(
            std::env::var("MISTRAL_API_KEY").ok(),
            std::env::var("LLM_API_KEY").ok(),
        );
        Self::new_with_key(model, settings, &api_key, api_timeout_secs)
    }

    /// A variable set to an empty or whitespace-only string is no
    /// configuration: the shared key only wins when the dedicated one is
    /// missing or blank, so a stray blank MISTRAL_API_KEY cannot shadow a
    /// valid LLM_API_KEY. Trimming matches the pre-flight validation in
    /// ai/mod.rs, which treats whitespace-only variables as unset.
    fn resolve_api_key(dedicated: Option<String>, shared: Option<String>) -> String {
        dedicated
            .filter(|key| !key.trim().is_empty())
            .or_else(|| shared.filter(|key| !key.trim().is_empty()))
            .unwrap_or_default()
    }

    pub(crate) fn new_with_key(
        model: String,
        settings: Option<&MistralSettings>,
        api_key: &str,
        api_timeout_secs: u64,
    ) -> Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        if api_key.is_empty() {
            // A keyless gateway is a legitimate deployment, but an operator
            // hitting a remote 401 must not have to guess why no credentials
            // were sent.
            tracing::warn!(
                "No Mistral API key (MISTRAL_API_KEY or LLM_API_KEY) is set or blank; requests to the Mistral endpoint will be unauthenticated"
            );
        } else {
            // A key with control characters (a stray newline from a
            // copy/paste accident, say) can never authenticate, so it fails
            // construction instead of degrading into unauthenticated posts.
            // The key may come from either variable, so the error names both.
            let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}"))
                .map_err(|_| {
                    anyhow::anyhow!(
                        "The Mistral API key (from MISTRAL_API_KEY or LLM_API_KEY) contains characters that cannot appear in an HTTP header value"
                    )
                })?;
            headers.insert("Authorization", value);
        }

        // A builder failure (broken TLS or proxy settings, say) is
        // returned rather than papered over with a bare client: that one
        // would carry neither the Authorization header nor the timeout,
        // and its 401 would point at the key.
        let client = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(api_timeout_secs))
            .build()
            .map_err(|e| {
                anyhow::Error::from(e).context("Failed to build the Mistral HTTP client")
            })?;

        let base_url = settings
            .and_then(|s| s.base_url.clone())
            .unwrap_or_else(|| Self::DEFAULT_BASE_URL.to_string());

        Ok(Self {
            context_window_size: settings
                .and_then(|s| s.context_window_size)
                .unwrap_or_else(|| Self::default_context_window_for_model(&model)),
            max_tokens: settings
                .and_then(|s| s.max_tokens)
                .unwrap_or(DEFAULT_MAX_TOKENS),
            effort: settings.and_then(|s| s.effort.clone()),
            // Prompt caching costs nothing and only shapes routing, so it
            // defaults on like the sibling providers' prompt_caching.
            prompt_caching: settings.is_none_or(|s| s.prompt_caching),
            base_url: Self::normalize_base_url(&base_url)?,
            model,
            client,
        })
    }

    /// Accepts the API host, any `…/v1` root (the Mistral API or a gateway
    /// behind a path prefix), or the full chat completions URL; any other
    /// path is a mistake this provider refuses rather than posts to.
    pub(crate) fn normalize_base_url(url: &str) -> Result<String> {
        let trimmed = url.trim_end_matches('/');

        let (base, path) = match trimmed.split_once("://") {
            Some((scheme, rest)) => match rest.split_once('/') {
                Some((host, path)) => (format!("{scheme}://{host}"), format!("/{}", path)),
                None => (trimmed.to_string(), String::new()),
            },
            None => {
                return Err(anyhow::anyhow!(
                    "Invalid url scheme in Mistral url {}",
                    redact_secret(url)
                ));
            }
        };

        let path = if path.ends_with("/chat/completions") {
            path
        } else if path.is_empty() || path == "/v1" {
            "/v1/chat/completions".to_string()
        } else if path.ends_with("/v1") {
            format!("{path}/chat/completions")
        } else {
            return Err(anyhow::anyhow!(
                "Invalid Mistral url {}",
                redact_secret(url)
            ));
        };

        Ok(format!("{base}{path}"))
    }

    /// Hosted zai-glm models take a 1M-token context; everything else
    /// defaults to the 128k Mistral tier. `[ai.mistral] context_window_size`
    /// overrides both.
    pub fn default_context_window_for_model(model: &str) -> usize {
        let lowered = model.to_ascii_lowercase();
        if lowered.starts_with("zai-glm-") || lowered.starts_with("glm-") {
            1_048_576
        } else {
            131_072
        }
    }

    fn translate_request(&self, request: AiRequest) -> MistralRequest {
        // Computed before the system prompt and tools are consumed below:
        // the key names exactly the prefix those two fields carry.
        let prompt_cache_key = self.prompt_cache_key(&request);

        let mut messages = Vec::new();

        if let Some(system_text) = request.system {
            messages.push(MistralMessage {
                role: "system".to_string(),
                content: Some(system_text.into()),
                tool_calls: None,
                tool_call_id: None,
            });
        }

        for msg in request.messages {
            match msg.role {
                AiRole::System => {
                    messages.push(MistralMessage {
                        role: "system".to_string(),
                        content: msg.content.map(MistralRequestContent::Text),
                        tool_calls: None,
                        tool_call_id: None,
                    });
                }
                AiRole::User => {
                    messages.push(MistralMessage {
                        role: "user".to_string(),
                        content: msg.content.map(MistralRequestContent::Text),
                        tool_calls: None,
                        tool_call_id: None,
                    });
                }
                AiRole::Assistant => {
                    messages.push(MistralMessage {
                        role: "assistant".to_string(),
                        content: assistant_content(msg.content, msg.thought),
                        tool_calls: msg.tool_calls.map(|tc| {
                            tc.into_iter()
                                .map(|t| MistralToolCall {
                                    id: t.id,
                                    tool_type: "function".to_string(),
                                    function: MistralToolCallFunction {
                                        name: t.function_name,
                                        arguments: serde_json::to_string(&t.arguments)
                                            .unwrap_or_else(|_| "null".to_string()),
                                    },
                                })
                                .collect()
                        }),
                        tool_call_id: None,
                    });
                }
                AiRole::Tool => {
                    messages.push(MistralMessage {
                        role: "tool".to_string(),
                        content: msg.content.map(MistralRequestContent::Text),
                        tool_calls: None,
                        tool_call_id: msg.tool_call_id,
                    });
                }
            }
        }

        let tools = request.tools.and_then(|t| {
            if t.is_empty() {
                None
            } else {
                Some(
                    t.into_iter()
                        .map(|tool| MistralTool {
                            tool_type: "function".to_string(),
                            function: MistralFunction {
                                name: tool.name,
                                description: tool.description,
                                parameters: tool.parameters,
                            },
                        })
                        .collect(),
                )
            }
        });

        let response_format = match request.response_format {
            Some(AiResponseFormat::Json { .. }) => Some(serde_json::json!({"type": "json_object"})),
            Some(AiResponseFormat::Text) | None => None,
        };

        // A json_object gate may require the word json to appear in the
        // messages. The system prompt already carries the schema instruction,
        // so this only fires when a stage asks for JSON without one.
        if response_format
            .as_ref()
            .is_some_and(|rf| rf["type"] == "json_object")
        {
            if let Some(user_msg) = messages.iter_mut().find(|m| m.role == "user") {
                if let Some(content) = user_msg.text_or_default_mut()
                    && !content.to_lowercase().contains("json")
                {
                    content.push_str("\nRespond in JSON format.");
                }
            } else {
                messages.push(MistralMessage {
                    role: "user".to_string(),
                    content: Some("Respond in JSON format.".to_string().into()),
                    tool_calls: None,
                    tool_call_id: None,
                });
            }
        }

        // A stage's own effort wins; the configured level is the default. A
        // level the model rejects comes back as a 400 naming the accepted
        // set, which classifies fatal.
        let reasoning_effort = request
            .reasoning_effort
            .map(|e| effort_value(e).to_string())
            .or_else(|| self.configured_effort());

        MistralRequest {
            model: self.model.clone(),
            messages,
            tools,
            temperature: request.temperature,
            max_tokens: Some(self.max_tokens),
            reasoning_effort,
            response_format,
            prompt_cache_key,
        }
    }

    fn configured_effort(&self) -> Option<String> {
        self.effort
            .as_ref()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
    }

    /// The stable `prompt_cache_key` for a request: a digest of the model,
    /// the system prompt, and the tool definitions. The system prompt embeds
    /// the reviewed patchset's commit SHAs, diff, and prefetched context, so
    /// the key is shared by every tool round and stage of the same patchset,
    /// not across patchsets, and the patch text is hashed into the digest.
    /// One key per patchset routes all those requests to the cache that
    /// already holds the prefix. The value is a digest, so no prompt content
    /// travels inside it.
    fn prompt_cache_key(&self, request: &AiRequest) -> Option<String> {
        if !self.prompt_caching {
            return None;
        }
        let tools = request
            .tools
            .as_deref()
            .filter(|tools| !tools.is_empty())
            .unwrap_or(&[]);
        let mut hasher = Sha256::new();
        hasher.update(self.model.as_bytes());
        hasher.update(b"\0");
        hasher.update(request.system.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"\0");
        hasher.update(serde_json::to_vec(tools).unwrap_or_default());
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Some(hex[..32].to_string())
    }

    async fn post_request(&self, body: &MistralRequest) -> Result<MistralResponse, MistralError> {
        let res = match self.client.post(&self.base_url).json(body).send().await {
            Ok(res) => res,
            Err(e) => {
                if crate::ai::is_permanent_transport_error(&e) {
                    // Fail fast like the sibling providers instead of
                    // climbing the backoff ladder for a failure no retry
                    // can fix. The error surfaces through the returned
                    // class, so it is not logged here.
                    return Err(MistralError::PermanentError(redact_secret(&format!(
                        "{:#}",
                        anyhow::Error::from(e)
                    ))));
                }
                let err_str = redact_secret(&format!("{:#}", anyhow::Error::from(e)));
                tracing::error!(
                    "{}Mistral request failed (transport): {}",
                    crate::ai::get_log_prefix(),
                    err_str
                );
                return Err(MistralError::TransientError(
                    Duration::from_secs(30),
                    err_str,
                ));
            }
        };

        if res.status().is_success() {
            let status = res.status();
            let body_text = res.text().await.map_err(|e| {
                let err_str = redact_secret(&format!("{:#}", anyhow::Error::from(e)));
                tracing::error!(
                    "{}Failed to read Mistral response body: {}",
                    crate::ai::get_log_prefix(),
                    err_str
                );
                MistralError::TransientError(Duration::from_secs(30), err_str)
            })?;
            return match serde_json::from_str::<MistralResponse>(&body_text) {
                Ok(response) => {
                    let usage = response.usage.as_ref();
                    let reasoning = usage
                        .and_then(|u| u.completion_tokens_details.as_ref())
                        .and_then(|d| d.reasoning_tokens)
                        .unwrap_or(0);
                    tracing::debug!(
                        "{}Mistral response received. Tokens: in={}, out={} (reasoning={})",
                        crate::ai::get_log_prefix(),
                        usage.map_or(0, |u| u.prompt_tokens),
                        usage.map_or(0, |u| u.completion_tokens),
                        reasoning
                    );
                    Ok(response)
                }
                Err(e) => {
                    tracing::error!(
                        "{}Failed to decode Mistral response: {}",
                        crate::ai::get_log_prefix(),
                        e
                    );
                    Err(MistralError::ApiError(
                        status,
                        format!("Parse error: {}", e),
                    ))
                }
            };
        }

        let status = res.status();
        let status_code = status.as_u16();

        let retry_after_duration = res
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|secs| Duration::from_secs(secs).min(crate::ai::quota::MAX_RETRY_AFTER));

        let error_text = redact_secret(&res.text().await.unwrap_or_default());

        match status_code {
            429 => {
                let retry_duration = retry_after_duration.unwrap_or(crate::ai::DEFAULT_RETRY_AFTER);
                tracing::warn!(
                    "{}Mistral 429 Rate Limit. Retry in {}s",
                    crate::ai::get_log_prefix(),
                    retry_duration.as_secs_f64()
                );
                Err(MistralError::RateLimitExceeded(retry_duration))
            }
            401 | 403 => Err(MistralError::AuthenticationError(error_text)),
            500..=599 => {
                tracing::warn!(
                    "{}Mistral Server Error {}: {}",
                    crate::ai::get_log_prefix(),
                    status,
                    error_text
                );
                Err(MistralError::TransientError(
                    retry_after_duration.unwrap_or(Duration::from_secs(0)),
                    error_text,
                ))
            }
            _ => Err(MistralError::ApiError(status, error_text)),
        }
    }
}

/// Splits a reply's content into the answer text and the chain of thought.
/// `text` blocks concatenate in order; each `thinking` block's nested chunks
/// concatenate into the thought. Content the provider does not recognize is
/// dropped rather than failing the reply.
fn split_content(content: Option<MistralContent>) -> (Option<String>, Option<String>) {
    let blocks = match content {
        None | Some(MistralContent::Other(_)) => return (None, None),
        Some(MistralContent::Text(text)) => return (non_empty(text), None),
        Some(MistralContent::Blocks(blocks)) => blocks,
    };

    let mut text = String::new();
    let mut thought = String::new();
    for block in blocks {
        let MistralBlock::Known(block) = block else {
            continue;
        };
        match block.block_type.as_str() {
            "text" => {
                if let Some(part) = block.text {
                    text.push_str(&part);
                }
            }
            "thinking" => {
                if let Some(parts) = block.thinking {
                    for part in parts {
                        if let Some(text) = part.text {
                            thought.push_str(&text);
                        }
                    }
                } else if let Some(part) = block.text {
                    thought.push_str(&part);
                }
            }
            _ => {}
        }
    }
    (non_empty(text), non_empty(thought))
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

/// The lowercase `reasoning_effort` level a stage's effort maps to. The API
/// also accepts "none", "minimal", "xhigh" and "max", which the stage
/// machinery never asks for.
fn effort_value(effort: crate::ai::ReasoningEffort) -> &'static str {
    match effort {
        crate::ai::ReasoningEffort::Low => "low",
        crate::ai::ReasoningEffort::Medium => "medium",
        crate::ai::ReasoningEffort::High => "high",
    }
}

fn translate_ai_response(resp: MistralResponse) -> Result<AiResponse> {
    let choice = resp
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No choices in response"))?;

    let (content, thought) = split_content(choice.message.content);
    let tool_calls = choice.message.tool_calls.map(|tc| {
        tc.into_iter()
            .map(|t| {
                let arguments: Value =
                    serde_json::from_str(&t.function.arguments).unwrap_or(Value::Null);
                ToolCall {
                    id: t.id,
                    function_name: t.function.name,
                    arguments,
                    thought_signature: None,
                }
            })
            .collect()
    });

    // "length" is the output-cap reason, "model_length" the context-window
    // one; both mean the reply was cut off.
    let truncated = matches!(choice.finish_reason.as_str(), "length" | "model_length");

    if truncated {
        tracing::warn!(
            "{}Mistral response truncated due to finish_reason = {}.",
            crate::ai::get_log_prefix(),
            choice.finish_reason
        );
    }

    // A 200 carrying finish_reason "error" is a failed reply, not a complete
    // one: surface it as transient so the turn is retried and evicted from
    // the response cache instead of being cached or kept in history.
    if choice.finish_reason == "error" {
        return Err(MistralError::TransientError(
            crate::ai::DEFAULT_RETRY_AFTER,
            "Mistral reply carries finish_reason \"error\"".to_string(),
        )
        .into());
    }

    // prompt_tokens already counts the cached prefix, so a cached_tokens
    // breakdown above prompt_tokens is dropped rather than trusted: a
    // consumer subtracting it for uncached input still gets zero.
    let usage_counts = resp.usage.unwrap_or_default();
    let cached = usage_counts
        .prompt_tokens_details
        .and_then(|d| d.cached_tokens)
        .filter(|&c| c <= usage_counts.prompt_tokens)
        .unwrap_or(0);

    let usage = Some(AiUsage {
        prompt_tokens: usage_counts.prompt_tokens as usize,
        completion_tokens: usage_counts.completion_tokens as usize,
        total_tokens: usage_counts.total_tokens as usize,
        cached_tokens: (cached > 0).then_some(cached as usize),
    });

    Ok(AiResponse {
        content,
        thought,
        thought_signature: None,
        tool_calls,
        usage,
        truncated,
    })
}

#[async_trait]
impl AiProvider for MistralClient {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        tracing::debug!("{}Sending Mistral request...", crate::ai::get_log_prefix());

        let body = self.translate_request(request);
        let resp = self.post_request(&body).await?;
        translate_ai_response(resp)
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: self.model.clone(),
            context_window_size: self.context_window_size,
        }
    }

    fn cache_identity(&self) -> String {
        // The endpoint and the output cap shape the reply but travel outside
        // the request, so the bare model name cannot distinguish them. A call
        // that hit the default max_tokens cap comes back empty with
        // finish_reason "length"; raising max_tokens has to miss that entry
        // rather than replay it. The configured effort level shapes the reply
        // the same way, so it joins the identity when set - normalized the
        // same way it is sent, so a padded value does not miss wire-identical
        // entries. The base URL is redacted so embedded gateway credentials
        // never reach the cache file.
        let max_tokens = self.max_tokens.to_string();
        let base_url = redact_secret(&self.base_url);
        let effort = self.configured_effort();
        crate::ai::cache_identity_with(
            &self.model,
            &[
                ("max_tokens", Some(max_tokens.as_str())),
                ("base_url", Some(base_url.as_str())),
                ("effort", effort.as_deref()),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::{AiMessage, AiTool, ReasoningEffort};
    use serde_json::json;

    /// Settings with every knob unset and caching on: the serde-parsed
    /// shape of an empty `[ai.mistral]` table. The struct has no `Default`
    /// impl, so tests spell out the parsed defaults here.
    fn default_settings() -> MistralSettings {
        MistralSettings {
            base_url: None,
            max_tokens: None,
            effort: None,
            context_window_size: None,
            prompt_caching: true,
        }
    }

    fn settings(base_url: Option<&str>, effort: Option<&str>) -> MistralSettings {
        MistralSettings {
            base_url: base_url.map(str::to_string),
            effort: effort.map(str::to_string),
            ..default_settings()
        }
    }

    fn client(base_url: &str) -> MistralClient {
        MistralClient::new_with_key(
            "zai-glm-5-3-flash".to_string(),
            Some(&settings(Some(base_url), None)),
            "test-key",
            30,
        )
        .unwrap()
    }

    fn empty_request() -> AiRequest {
        AiRequest {
            system: None,
            messages: vec![],
            tools: None,
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        }
    }

    fn message(role: AiRole, content: &str) -> AiMessage {
        AiMessage {
            role,
            content: Some(content.to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    #[test]
    fn base_url_forms_land_on_chat_completions() {
        for form in [
            "https://api.mistral.ai",
            "https://api.mistral.ai/",
            "https://api.mistral.ai/v1",
            "https://api.mistral.ai/v1/",
            "https://api.mistral.ai/v1/chat/completions",
        ] {
            let c = MistralClient::new_with_key(
                "m".to_string(),
                Some(&settings(Some(form), None)),
                "k",
                30,
            )
            .unwrap();
            assert_eq!(c.base_url, "https://api.mistral.ai/v1/chat/completions");
        }

        // A gateway behind another path prefix keeps that prefix.
        let gateway = MistralClient::new_with_key(
            "m".to_string(),
            Some(&settings(Some("https://gw.example/api/v1"), None)),
            "k",
            30,
        )
        .unwrap();
        assert_eq!(
            gateway.base_url,
            "https://gw.example/api/v1/chat/completions"
        );

        // Anything else is refused rather than posted to.
        for bad in ["https://api.mistral.ai/v1/other", "api.mistral.ai"] {
            assert!(
                MistralClient::new_with_key(
                    "m".to_string(),
                    Some(&settings(Some(bad), None)),
                    "k",
                    30
                )
                .is_err()
            );
        }
    }

    #[test]
    fn context_window_defaults_by_model_and_stays_overridable() {
        assert_eq!(
            MistralClient::default_context_window_for_model("zai-glm-5-3-flash"),
            1_048_576
        );
        assert_eq!(
            MistralClient::default_context_window_for_model("GLM-5"),
            1_048_576
        );
        assert_eq!(
            MistralClient::default_context_window_for_model("mistral-large-latest"),
            131_072
        );

        let c = MistralClient::new_with_key(
            "m".to_string(),
            Some(&MistralSettings {
                context_window_size: Some(4096),
                ..default_settings()
            }),
            "k",
            30,
        )
        .unwrap();
        assert_eq!(c.get_capabilities().context_window_size, 4096);
        assert_eq!(c.get_capabilities().model_name, "m");
    }

    #[test]
    fn request_translation_maps_roles_tools_and_effort() {
        let c = client("https://api.mistral.ai");
        let request = AiRequest {
            conversation_id: None,
            system: Some("be brief".to_string()),
            messages: vec![
                message(AiRole::User, "hi"),
                AiMessage {
                    role: AiRole::Assistant,
                    content: None,
                    thought: None,
                    thought_signature: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_1".to_string(),
                        function_name: "lookup".to_string(),
                        arguments: json!({"q": "x"}),
                        thought_signature: None,
                    }]),
                    tool_call_id: None,
                },
                AiMessage {
                    role: AiRole::Tool,
                    content: Some("result".to_string()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: Some("call_1".to_string()),
                },
            ],
            tools: Some(vec![AiTool {
                name: "lookup".to_string(),
                description: "finds things".to_string(),
                parameters: json!({"type": "object"}),
            }]),
            temperature: Some(1.0),
            response_format: Some(AiResponseFormat::Text),
            context_tag: None,
            reasoning_effort: Some(ReasoningEffort::Low),
        };

        let body = c.translate_request(request);
        assert_eq!(body.model, "zai-glm-5-3-flash");
        assert_eq!(body.max_tokens, Some(32768));
        assert_eq!(body.temperature, Some(1.0));
        assert_eq!(body.reasoning_effort.as_deref(), Some("low"));

        assert_eq!(body.messages.len(), 4);
        assert_eq!(body.messages[0].role, "system");
        assert_eq!(body.messages[1].role, "user");

        // An assistant tool call travels as a typed call with the arguments
        // serialized back to the JSON string the API expects.
        let calls = body.messages[2].tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].tool_type, "function");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "lookup");
        assert_eq!(calls[0].function.arguments, r#"{"q":"x"}"#);

        // The tool result names the call it answers.
        assert_eq!(body.messages[3].tool_call_id.as_deref(), Some("call_1"));

        let tools = body.tools.as_ref().unwrap();
        assert_eq!(tools[0].tool_type, "function");
        assert_eq!(tools[0].function.name, "lookup");
        assert_eq!(tools[0].function.parameters, json!({"type": "object"}));

        // Text mode serializes without a response_format field at all, which
        // is what endpoints that do not know the parameter need.
        let text = serde_json::to_string(&body).unwrap();
        assert!(!text.contains("response_format"));
    }

    #[test]
    fn json_mode_appends_instruction_when_the_prompt_omits_the_word() {
        let c = client("https://api.mistral.ai");
        let request = AiRequest {
            messages: vec![message(AiRole::User, "list them")],
            response_format: Some(AiResponseFormat::Json { schema: None }),
            ..empty_request()
        };

        let body = c.translate_request(request);
        assert_eq!(
            body.response_format.as_ref().unwrap()["type"],
            "json_object"
        );
        assert_eq!(
            body.messages[0].content,
            Some(MistralRequestContent::Text(
                "list them\nRespond in JSON format.".to_string()
            ))
        );
    }

    #[test]
    fn json_mode_leaves_a_prompt_that_already_names_json_alone() {
        let c = client("https://api.mistral.ai");
        let request = AiRequest {
            messages: vec![message(AiRole::User, "produce JSON please")],
            response_format: Some(AiResponseFormat::Json { schema: None }),
            ..empty_request()
        };

        let body = c.translate_request(request);
        assert_eq!(
            body.messages[0].content,
            Some(MistralRequestContent::Text(
                "produce JSON please".to_string()
            ))
        );
    }

    #[test]
    fn assistant_thought_travels_back_as_a_thinking_block() {
        let c = client("https://api.mistral.ai");
        let body = c.translate_request(AiRequest {
            messages: vec![
                message(AiRole::User, "hi"),
                AiMessage {
                    role: AiRole::Assistant,
                    content: Some("mid answer".to_string()),
                    thought: Some("hmm".to_string()),
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
                message(AiRole::User, "go on"),
            ],
            ..empty_request()
        });

        // The chain of thought the session kept is re-sent as a typed
        // thinking block ahead of the answer text, keeping a reasoning model
        // stateful across tool rounds.
        let wire = serde_json::to_value(&body).unwrap();
        assert_eq!(
            wire["messages"][1]["content"],
            json!([
                {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                {"type": "text", "text": "mid answer"}
            ])
        );

        // Without a thought the plain string form is used, and a blank
        // thought is dropped rather than sent as an empty block.
        let messages = c
            .translate_request(AiRequest {
                messages: vec![AiMessage {
                    role: AiRole::Assistant,
                    content: Some("answer".to_string()),
                    thought: Some("   ".to_string()),
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: None,
                }],
                ..empty_request()
            })
            .messages;
        let wire = serde_json::to_value(&messages).unwrap();
        assert_eq!(wire[0]["content"], json!("answer"));

        // The production tool round keeps the thought AND the tool calls on
        // the same assistant turn: block-form content travels next to the
        // calls array, which is the shape verified against the live chat
        // completions endpoint.
        let messages = c
            .translate_request(AiRequest {
                messages: vec![AiMessage {
                    role: AiRole::Assistant,
                    content: Some("checking".to_string()),
                    thought: Some("hmm".to_string()),
                    thought_signature: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_1".to_string(),
                        function_name: "lookup".to_string(),
                        arguments: json!({"q": "x"}),
                        thought_signature: None,
                    }]),
                    tool_call_id: None,
                }],
                ..empty_request()
            })
            .messages;
        assert_eq!(messages[0].tool_calls.as_ref().unwrap().len(), 1);
        let wire = serde_json::to_value(&messages).unwrap();
        assert_eq!(
            wire[0]["content"],
            json!([
                {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                {"type": "text", "text": "checking"}
            ])
        );
    }

    #[test]
    fn missing_api_key_builds_but_malformed_one_is_refused() {
        // A keyless gateway is a legitimate deployment; it still builds.
        let c = MistralClient::new_with_key("m".to_string(), None, "", 30).unwrap();
        assert_eq!(c.get_capabilities().model_name, "m");

        // A key that can never form a valid header value fails construction
        // instead of degrading into unauthenticated requests.
        let err = MistralClient::new_with_key("m".to_string(), None, "bad\nkey", 30)
            .err()
            .expect("a malformed key must fail construction");
        assert!(
            err.to_string()
                .contains("characters that cannot appear in an HTTP header"),
            "{err}"
        );
    }

    #[test]
    fn configured_effort_fills_in_when_a_stage_does_not_ask() {
        let c = MistralClient::new_with_key(
            "m".to_string(),
            Some(&settings(None, Some("medium"))),
            "k",
            30,
        )
        .unwrap();

        let body = c.translate_request(empty_request());
        assert_eq!(body.reasoning_effort.as_deref(), Some("medium"));

        // A stage's own level still wins over the configured one.
        let body = c.translate_request(AiRequest {
            reasoning_effort: Some(ReasoningEffort::High),
            ..empty_request()
        });
        assert_eq!(body.reasoning_effort.as_deref(), Some("high"));
    }

    fn response(body: serde_json::Value) -> AiResponse {
        translate_ai_response(serde_json::from_value(body).unwrap()).unwrap()
    }

    fn choices_message(message: serde_json::Value, finish_reason: &str) -> serde_json::Value {
        json!({
            "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
    }

    #[test]
    fn string_content_parses_with_usage() {
        let r = response(choices_message(
            json!({"role": "assistant", "content": "hello"}),
            "stop",
        ));
        assert_eq!(r.content.as_deref(), Some("hello"));
        assert_eq!(r.thought, None);
        assert!(!r.truncated);
        assert_eq!(r.tool_calls, None);

        let usage = r.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.cached_tokens, None);
    }

    #[test]
    fn thinking_blocks_split_into_content_and_thought() {
        let r = response(choices_message(
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": [
                    {"type": "text", "text": "step 1 "},
                    {"type": "text", "text": "step 2"},
                ]},
                {"type": "text", "text": "The answer."},
            ]}),
            "stop",
        ));
        assert_eq!(r.thought.as_deref(), Some("step 1 step 2"));
        assert_eq!(r.content.as_deref(), Some("The answer."));
    }

    #[test]
    fn unknown_blocks_and_null_content_degrade_to_nothing() {
        let r = response(choices_message(
            json!({"role": "assistant", "content": [
                {"type": "image_url", "image_url": {"url": "https://x"}},
            ]}),
            "stop",
        ));
        assert_eq!(r.content, None);
        assert_eq!(r.thought, None);

        let r = response(choices_message(
            json!({"role": "assistant", "content": null}),
            "stop",
        ));
        assert_eq!(r.content, None);
        assert_eq!(r.thought, None);
    }

    #[test]
    fn unrecognized_non_null_content_shapes_decode_to_nothing() {
        // An object shape the provider does not know, and a block array
        // whose blocks carry no recognizable type: either used to fail the
        // whole reply decode, and must instead cost a lost fragment.
        let r = response(choices_message(
            json!({"role": "assistant", "content": {"novel": {"kind": "audio"}}}),
            "stop",
        ));
        assert_eq!(r.content, None);
        assert_eq!(r.thought, None);

        let r = response(choices_message(
            json!({"role": "assistant", "content": [{"text": "no type field"}]}),
            "stop",
        ));
        assert_eq!(r.content, None);
        assert_eq!(r.thought, None);
    }

    #[test]
    fn tool_calls_parse_arguments_from_the_wire_string() {
        let r = response(choices_message(
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_9", "type": "function",
                 "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}},
            ]}),
            "tool_calls",
        ));
        let calls = r.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_9");
        assert_eq!(calls[0].function_name, "lookup");
        assert_eq!(calls[0].arguments, json!({"q": "x"}));
        assert_eq!(calls[0].thought_signature, None);
    }

    #[test]
    fn finish_reason_length_marks_truncation() {
        let r = response(choices_message(
            json!({"role": "assistant", "content": "half a"}),
            "length",
        ));
        assert!(r.truncated);
    }

    #[test]
    fn finish_reason_model_length_marks_truncation() {
        let r = response(choices_message(
            json!({"role": "assistant", "content": "half a"}),
            "model_length",
        ));
        assert!(r.truncated);
    }

    #[test]
    fn finish_reason_error_is_a_transient_failure() {
        // A 200 with finish_reason "error" is a failed reply: it must not
        // come back as Ok, or the broken turn gets cached and kept.
        let r = choices_message(json!({"role": "assistant", "content": "partial"}), "error");
        let err = translate_ai_response(serde_json::from_value(r).unwrap()).unwrap_err();
        assert!(
            matches!(
                crate::ai::classify_ai_error(&err),
                AiErrorClass::Transient { .. }
            ),
            "{err:#}"
        );
    }

    #[test]
    fn one_unrecognized_block_drops_only_itself() {
        let r = response(json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                {"unexpected": "shape"},
                {"type": "text", "text": "answer"}
            ]}, "finish_reason": "stop"}]
        }));
        assert_eq!(r.content.as_deref(), Some("answer"));
        assert_eq!(r.thought.as_deref(), Some("hmm"));
    }

    #[test]
    fn null_or_misshapen_usage_costs_accounting_not_the_completion() {
        for usage in [json!(null), json!({"prompt_tokens": "many"})] {
            let r = response(json!({
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                "usage": usage
            }));
            assert_eq!(r.content.as_deref(), Some("ok"));
            let usage = r.usage.unwrap();
            assert_eq!(usage.total_tokens, 0);
        }
    }

    #[test]
    fn invalid_base_url_error_redacts_credentials() {
        let err = MistralClient::normalize_base_url(
            "https://user:secret@gw.example/bad/path?key=topsecret",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("[REDACTED]"), "{err}");
        assert!(!err.contains("topsecret"), "{err}");
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn implausible_cached_tokens_are_dropped() {
        let over = json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
                      "prompt_tokens_details": {"cached_tokens": 400}}
        });
        assert_eq!(response(over).usage.unwrap().cached_tokens, None);

        let plausible = json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
                      "prompt_tokens_details": {"cached_tokens": 40}}
        });
        assert_eq!(response(plausible).usage.unwrap().cached_tokens, Some(40));
    }

    #[test]
    fn error_classification_covers_all_variants() {
        // Routed through classify_ai_error so the typed_ai_error downcast
        // list in ai/mod.rs is exercised, not just the trait method.
        let cases: Vec<(MistralError, AiErrorClass)> = vec![
            (
                MistralError::RateLimitExceeded(Duration::from_secs(5)),
                AiErrorClass::RateLimit {
                    retry_after: Duration::from_secs(5),
                },
            ),
            (
                MistralError::AuthenticationError("no".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                MistralError::TransientError(Duration::from_secs(9), "e".to_string()),
                AiErrorClass::Transient {
                    retry_after: Duration::from_secs(9),
                },
            ),
            (
                MistralError::PermanentError("e".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                MistralError::ApiError(reqwest::StatusCode::BAD_REQUEST, "e".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                MistralError::ApiError(reqwest::StatusCode::BAD_GATEWAY, "e".to_string()),
                AiErrorClass::Transient {
                    retry_after: crate::ai::DEFAULT_RETRY_AFTER,
                },
            ),
        ];
        for (err, expected) in cases {
            let err: anyhow::Error = err.into();
            assert_eq!(crate::ai::classify_ai_error(&err), expected);
        }
    }

    #[test]
    fn cache_identity_distinguishes_request_shaping_knobs() {
        let bare = client("https://api.mistral.ai").cache_identity();
        assert_eq!(
            bare,
            "zai-glm-5-3-flash|max_tokens=32768|base_url=https://api.mistral.ai/v1/chat/completions"
        );

        // The configured effort rides along when set.
        let with_effort = MistralClient::new_with_key(
            "zai-glm-5-3-flash".to_string(),
            Some(&settings(Some("https://api.mistral.ai"), Some("low"))),
            "k",
            30,
        )
        .unwrap()
        .cache_identity();
        assert_ne!(bare, with_effort);
        assert!(with_effort.contains("|effort=low"));

        // A different max_tokens must not replay a capped-empty reply.
        let with_cap = MistralClient::new_with_key(
            "zai-glm-5-3-flash".to_string(),
            Some(&MistralSettings {
                base_url: Some("https://api.mistral.ai".to_string()),
                max_tokens: Some(1024),
                ..default_settings()
            }),
            "k",
            30,
        )
        .unwrap()
        .cache_identity();
        assert_ne!(bare, with_cap);
        assert!(with_cap.contains("|max_tokens=1024"));
    }

    /// A client with prompt caching on, the way it is built with the knob
    /// left at its default.
    fn caching_client(base_url: &str) -> MistralClient {
        MistralClient::new_with_key(
            "zai-glm-5-3-flash".to_string(),
            Some(&MistralSettings {
                base_url: Some(base_url.to_string()),
                ..default_settings()
            }),
            "k",
            30,
        )
        .unwrap()
    }

    fn lookup_tool() -> AiTool {
        AiTool {
            name: "lookup".to_string(),
            description: "finds things".to_string(),
            parameters: json!({"type": "object"}),
        }
    }

    #[test]
    fn prompt_cache_key_is_stable_across_tool_rounds() {
        let c = caching_client("https://api.mistral.ai");
        let tools = || Some(vec![lookup_tool()]);

        // Round 1: the system prompt, the tools, and the user prompt.
        let round1 = AiRequest {
            system: Some("review the patch".to_string()),
            messages: vec![message(AiRole::User, "review this")],
            tools: tools(),
            ..empty_request()
        };

        // Round 3: the same system prompt and tools, with the conversation
        // the earlier rounds left behind, chain of thought included.
        let round3 = AiRequest {
            system: Some("review the patch".to_string()),
            messages: vec![
                message(AiRole::User, "review this"),
                AiMessage {
                    role: AiRole::Assistant,
                    content: None,
                    thought: Some("hmm".to_string()),
                    thought_signature: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_1".to_string(),
                        function_name: "lookup".to_string(),
                        arguments: json!({"q": "x"}),
                        thought_signature: None,
                    }]),
                    tool_call_id: None,
                },
                AiMessage {
                    role: AiRole::Tool,
                    content: Some("result".to_string()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: Some("call_1".to_string()),
                },
            ],
            tools: tools(),
            ..empty_request()
        };

        let key1 = c.translate_request(round1).prompt_cache_key.unwrap();
        let key3 = c.translate_request(round3).prompt_cache_key.unwrap();
        assert_eq!(
            key1, key3,
            "every round of a session shares one key, so the grown prefix stays cached"
        );

        // A key is a digest: it does not carry prompt content itself.
        assert!(!key1.contains("review"));

        // A different stage's system prompt names a different cache group.
        let other_stage = AiRequest {
            system: Some("classify the report".to_string()),
            messages: vec![message(AiRole::User, "review this")],
            tools: tools(),
            ..empty_request()
        };
        assert_ne!(
            key1,
            c.translate_request(other_stage).prompt_cache_key.unwrap()
        );

        // So does a different tool set: the prefix it shares is not the same.
        let no_tools = AiRequest {
            system: Some("review the patch".to_string()),
            messages: vec![message(AiRole::User, "review this")],
            tools: None,
            ..empty_request()
        };
        assert_ne!(
            key1,
            c.translate_request(no_tools).prompt_cache_key.unwrap()
        );
    }

    #[test]
    fn prompt_caching_defaults_on_and_turning_it_off_drops_the_field() {
        // No [ai.mistral] table: caching is on, like the sibling providers.
        let on =
            MistralClient::new_with_key("zai-glm-5-3-flash".to_string(), None, "k", 30).unwrap();
        let body = on.translate_request(AiRequest {
            system: Some("sys".to_string()),
            messages: vec![message(AiRole::User, "hi")],
            ..empty_request()
        });
        let key = body.prompt_cache_key.expect("caching on sends a key");
        assert_eq!(key.len(), 32);

        // prompt_caching = false: the field leaves the request entirely, so
        // a gateway that rejects it keeps working.
        let off = MistralClient::new_with_key(
            "zai-glm-5-3-flash".to_string(),
            Some(&MistralSettings {
                base_url: Some("https://api.mistral.ai".to_string()),
                prompt_caching: false,
                ..default_settings()
            }),
            "k",
            30,
        )
        .unwrap();
        let body = off.translate_request(AiRequest {
            system: Some("sys".to_string()),
            messages: vec![message(AiRole::User, "hi")],
            ..empty_request()
        });
        assert!(body.prompt_cache_key.is_none());
        assert!(
            !serde_json::to_string(&body)
                .unwrap()
                .contains("prompt_cache_key")
        );
    }

    /// A stub chat completions server that records every request and answers
    /// with a thinking-blocks reply, so the full round trip is exercised.
    #[cfg(feature = "server")]
    async fn capturing_server() -> anyhow::Result<(
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<(axum::http::HeaderMap, Value)>>>,
        tokio::task::JoinHandle<()>,
    )> {
        use axum::{Json, Router, http::HeaderMap, routing::post};

        let captured: std::sync::Arc<tokio::sync::Mutex<Vec<(HeaderMap, Value)>>> =
            std::sync::Arc::default();
        let seen = std::sync::Arc::clone(&captured);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let seen = std::sync::Arc::clone(&seen);
                async move {
                    seen.lock().await.push((headers, body));
                    Json(json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": [
                            {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                            {"type": "text", "text": "answer"},
                        ]}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((base_url, captured, server))
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn round_trip_posts_the_mistral_shape_and_parses_thinking_blocks() -> anyhow::Result<()> {
        let (base_url, captured, _server) = capturing_server().await?;

        let client = MistralClient::new_with_key(
            "zai-glm-5-3-flash".to_string(),
            Some(&settings(Some(&base_url), None)),
            "sekret",
            30,
        )?;
        let response = client.generate_content(empty_request()).await?;

        let (headers, body) = captured
            .lock()
            .await
            .first()
            .expect("the request reached the stub")
            .clone();
        assert_eq!(headers["authorization"], "Bearer sekret");
        assert_eq!(body["model"], "zai-glm-5-3-flash");
        assert_eq!(body["max_tokens"], 32768);
        assert!(body.get("reasoning_effort").is_none());

        assert_eq!(response.content.as_deref(), Some("answer"));
        assert_eq!(response.thought.as_deref(), Some("hmm"));
        let usage = response.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.total_tokens), (3, 5));

        // A kept chain of thought re-emits on the next assistant turn as
        // content blocks shaped exactly like the blocks the API itself
        // emits in replies, so the wire form stays symmetric end to end.
        let follow_up = AiRequest {
            messages: vec![
                AiMessage {
                    role: AiRole::Assistant,
                    content: response.content.clone(),
                    thought: response.thought.clone(),
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
                AiMessage {
                    role: AiRole::User,
                    content: Some("go on".to_string()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
            ],
            ..empty_request()
        };
        client.generate_content(follow_up).await?;

        let (_, second) = captured
            .lock()
            .await
            .last()
            .expect("the follow-up reached the stub")
            .clone();
        assert_eq!(
            second["messages"][0]["content"],
            json!([
                {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                {"type": "text", "text": "answer"}
            ])
        );
        Ok(())
    }

    /// A stub chat completions server answering every POST with a fixed
    /// status, optional Retry-After seconds, and body.
    #[cfg(feature = "server")]
    async fn status_server(
        status: u16,
        retry_after: Option<u64>,
        body: &'static str,
    ) -> anyhow::Result<String> {
        use axum::{Router, response::IntoResponse, routing::post};

        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                let mut res = (
                    axum::http::StatusCode::from_u16(status).expect("test statuses are valid"),
                    body,
                )
                    .into_response();
                if let Some(secs) = retry_after {
                    res.headers_mut()
                        .insert("retry-after", axum::http::HeaderValue::from(secs));
                }
                res
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(base_url)
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn post_request_maps_http_failures_to_error_variants() -> anyhow::Result<()> {
        async fn probe(status: u16, retry_after: Option<u64>, body: &'static str) -> MistralError {
            let base_url = status_server(status, retry_after, body).await.unwrap();
            let client = MistralClient::new_with_key(
                "m".to_string(),
                Some(&settings(Some(&base_url), None)),
                "k",
                30,
            )
            .unwrap();
            client
                .post_request(&client.translate_request(empty_request()))
                .await
                .unwrap_err()
        }

        // A 429 honors the Retry-After header...
        let err = probe(429, Some(7), "slow down").await;
        assert!(
            matches!(err, MistralError::RateLimitExceeded(d) if d == Duration::from_secs(7)),
            "{err}"
        );

        // ...and falls back to the default when the header is absent.
        let err = probe(429, None, "slow down").await;
        assert!(
            matches!(err, MistralError::RateLimitExceeded(d) if d == crate::ai::DEFAULT_RETRY_AFTER),
            "{err}"
        );

        let err = probe(401, None, "{\"message\":\"bad key\"}").await;
        assert!(
            matches!(err, MistralError::AuthenticationError(ref t) if t.contains("bad key")),
            "{err}"
        );

        // A 5xx is transient with the body as the reason, delayed by a
        // Retry-After when the server sends one.
        let err = probe(500, None, "boom").await;
        assert!(
            matches!(err, MistralError::TransientError(d, ref t) if d.is_zero() && t == "boom"),
            "{err}"
        );
        let err = probe(500, Some(2), "boom").await;
        assert!(
            matches!(err, MistralError::TransientError(d, _) if d == Duration::from_secs(2)),
            "{err}"
        );

        // A 2xx whose body is not a chat completion is an API error, not a
        // silent success.
        let err = probe(200, None, "<html>not json</html>").await;
        assert!(
            matches!(err, MistralError::ApiError(_, ref t) if t.starts_with("Parse error")),
            "{err}"
        );

        Ok(())
    }

    /// An environment variable set to the empty string is no configuration:
    /// the shared key must win over a blank MISTRAL_API_KEY.
    #[test]
    fn empty_mistral_key_falls_through_to_the_shared_key() {
        let resolve = |dedicated: Option<&str>, shared: Option<&str>| {
            MistralClient::resolve_api_key(
                dedicated.map(str::to_string),
                shared.map(str::to_string),
            )
        };
        assert_eq!(resolve(Some("ded"), Some("shared")), "ded");
        assert_eq!(resolve(Some(""), Some("shared")), "shared");
        assert_eq!(resolve(None, Some("shared")), "shared");
        assert_eq!(resolve(Some(""), None), "");
        assert_eq!(resolve(None, None), "");
        // Whitespace-only is blank too, matching the pre-flight validation:
        // a " " key must fall through instead of sending a blank Bearer.
        assert_eq!(resolve(Some(" "), Some("shared")), "shared");
        assert_eq!(resolve(Some(" \n"), None), "");
        assert_eq!(resolve(None, Some("  "),), "");
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn redirect_loop_fails_fast_as_permanent() -> anyhow::Result<()> {
        // A self-redirecting stub exhausts reqwest's redirect budget, which
        // surfaces as a redirect transport error: the permanent arm must
        // return it without logging or climbing the backoff ladder.
        async fn bounce() -> axum::response::Redirect {
            axum::response::Redirect::temporary("/v1/chat/completions")
        }
        let app = axum::Router::new()
            .route("/", axum::routing::any(bounce))
            .route("/v1/chat/completions", axum::routing::any(bounce));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = MistralClient::new_with_key(
            "m".to_string(),
            Some(&settings(Some(&base_url), None)),
            "k",
            30,
        )?;
        let err = client
            .post_request(&client.translate_request(empty_request()))
            .await
            .unwrap_err();
        assert!(matches!(err, MistralError::PermanentError(_)), "{err}");
        Ok(())
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn transport_failure_maps_to_a_transient_error() -> anyhow::Result<()> {
        // A RefusedPort holds an unlistening ephemeral loopback socket open
        // for the test, so the connection is refused deterministically even
        // where port 1 is bound or filtered by a firewall.
        let refused = crate::ai::test_http::RefusedPort::new();
        let client = MistralClient::new_with_key(
            "m".to_string(),
            Some(&settings(Some(&refused.url), None)),
            "k",
            30,
        )?;
        let err = client
            .post_request(&client.translate_request(empty_request()))
            .await
            .unwrap_err();
        assert!(matches!(err, MistralError::TransientError(..)), "{err}");
        Ok(())
    }
}
