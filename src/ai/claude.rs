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

use crate::ai::claude_stream::{MessageStream, StreamError};
use crate::ai::sse::{ReadError, StreamEnd, is_event_stream, read_events};
use crate::ai::{
    AiErrorClass, AiProvider, AiRequest, AiResponse, AiRole, AiUsage, ClassifyAiError,
    ProviderCapabilities, ToolCall, classify_status_code,
};
use crate::utils::redact_secret;
use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::debug;

// --- Claude API Request/Response Types ---

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ClaudeMessage {
    pub role: String, // "user" or "assistant"
    pub content: Vec<ClaudeContent>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClaudeContent {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: String,
        /// api.anthropic.com always sets this, and it is what allows a
        /// thinking block to be sent back to the model.  Anthropic-compatible
        /// gateways do not necessarily return it, so accept a response without
        /// one: the block is not replayed unless a signature is known.
        #[serde(default)]
        signature: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub cache_type: String, // "ephemeral"
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SystemBlock {
    #[serde(rename = "type")]
    pub block_type: String, // "text"
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ClaudeTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClaudeRequest {
    pub model: String,
    pub messages: Vec<ClaudeMessage>,
    pub max_tokens: u32, // Required by Claude API
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ClaudeTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    /// Ask for an event stream.  Left out of the body unless set, so a
    /// request that does not stream is byte for byte what it was before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ThinkingConfig {
    #[serde(rename = "type")]
    pub thinking_type: String,
}

/// Effort is a top-level request field: the API rejects it inside `thinking`
/// with "thinking.adaptive.effort: Extra inputs are not permitted".
#[derive(Debug, Serialize, Deserialize)]
pub struct OutputConfig {
    pub effort: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClaudeResponse {
    pub id: String,
    pub content: Vec<ClaudeContent>,
    pub stop_reason: Option<String>,
    pub usage: ClaudeUsage,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClaudeUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClaudeErrorResponse {
    #[serde(rename = "type")]
    pub error_type: String,
    pub error: ClaudeErrorDetails,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ClaudeErrorDetails {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}

// --- Error Types ---

#[derive(Debug, thiserror::Error)]
pub enum ClaudeError {
    #[error("Rate limit exceeded, retry after {retry_after:?}: {detail}")]
    RateLimitExceeded {
        retry_after: Duration,
        /// Redacted, shortened body of the provider's answer.
        detail: String,
    },
    #[error("API overloaded, retry after {retry_after:?}: {detail}")]
    OverloadedError {
        retry_after: Duration,
        /// Redacted, shortened body of the provider's answer.
        detail: String,
    },
    #[error("Invalid request: {0}")]
    InvalidRequest(String),
    #[error("Authentication error: {0}")]
    AuthenticationError(String),
    #[error("API error {0}: {1}")]
    ApiError(reqwest::StatusCode, String),
    #[error("Transient error: {1}, retry after {0:?}")]
    TransientError(Duration, String),
}

impl ClassifyAiError for ClaudeError {
    fn ai_error_class(&self) -> AiErrorClass {
        match self {
            ClaudeError::RateLimitExceeded { retry_after, .. } => AiErrorClass::RateLimit {
                retry_after: *retry_after,
            },
            ClaudeError::OverloadedError { retry_after, .. }
            | ClaudeError::TransientError(retry_after, _) => AiErrorClass::Transient {
                retry_after: *retry_after,
            },
            ClaudeError::InvalidRequest(_) => AiErrorClass::Fatal,
            ClaudeError::AuthenticationError(_) => AiErrorClass::Fatal,
            ClaudeError::ApiError(status, _) => {
                classify_status_code(*status).unwrap_or(AiErrorClass::Fatal)
            }
        }
    }

    fn ai_error_detail(&self) -> Option<&str> {
        match self {
            ClaudeError::RateLimitExceeded { detail, .. }
            | ClaudeError::OverloadedError { detail, .. } => {
                (!detail.is_empty()).then_some(detail.as_str())
            }
            _ => None,
        }
    }
}

pub(crate) const TRANSPORT_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Types a transport failure as transient unless retrying cannot fix it.
pub(crate) fn transport_error(provider: &str, e: reqwest::Error) -> anyhow::Error {
    let is_permanent = crate::ai::is_permanent_transport_error(&e);
    let err_str = redact_secret(&format!("{:#}", anyhow::Error::from(e)));
    if is_permanent {
        return anyhow::anyhow!("{provider} request failed: {err_str}");
    }
    tracing::error!(
        "{}{} request failed (transport): {}",
        crate::ai::get_log_prefix(),
        provider,
        err_str
    );
    ClaudeError::TransientError(TRANSPORT_RETRY_AFTER, err_str).into()
}

/// Longest provider error body kept in an error value.
///
/// Gateways answer a rejected request with whole HTML pages, while the body
/// only exists to explain the failure in the one log line that reports it.
const ERROR_BODY_LIMIT: usize = 1024;

/// Redacts and shortens a response body so it can travel in an error value.
///
/// The body of a 429 or 5xx names the quota that was hit or the request the
/// gateway rejected, which is what tells an account-wide limit apart from a
/// per-model one or a transient proxy limit. It can also repeat credentials
/// from the request, hence the redaction, and it can be arbitrarily long,
/// hence the cut, which falls on a character boundary rather than a byte
/// offset so multi-byte text cannot panic.
pub(crate) fn loggable_body(body: &str) -> String {
    let redacted = redact_secret(body);
    match redacted.char_indices().nth(ERROR_BODY_LIMIT) {
        Some((index, _)) => format!("{}...", &redacted[..index]),
        None => redacted,
    }
}

/// Parses a Retry-After in seconds, capped at the quota manager's maximum.
pub(crate) fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs).min(crate::ai::quota::MAX_RETRY_AFTER))
}

// --- ClaudeClient ---

pub struct ClaudeClient {
    api_key: String,
    model: String,
    client: Client,
    enable_caching: bool,
    max_tokens: u32,
    base_url: String,
    thinking: Option<String>,
    effort: Option<String>,
    extra_headers: std::collections::HashMap<String, String>,
    /// Ask for an event stream, which keeps bytes flowing while the model
    /// works; see claude_stream.
    stream: bool,
}

impl ClaudeClient {
    pub fn new(
        model: String,
        enable_caching: bool,
        max_tokens: u32,
        base_url: String,
        thinking: Option<String>,
        effort: Option<String>,
        client_cert: Option<&std::path::Path>,
    ) -> Result<Self> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .or_else(|_| std::env::var("ANTHROPIC_AUTH_TOKEN"))
            .or_else(|_| std::env::var("LLM_API_KEY"))
            .unwrap_or_default();

        let extra_headers = Self::parse_env_headers();
        let client = match client_cert {
            Some(path) => Self::client_with_cert(path)?,
            None => Self::client_builder()
                .build()
                .context("Failed to build Claude HTTP client")?,
        };

        Ok(Self {
            api_key,
            model,
            client,
            enable_caching,
            max_tokens,
            base_url,
            thinking,
            effort,
            extra_headers,
            stream: false,
        })
    }

    /// Asks for each reply as an event stream rather than one document.
    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    fn client_with_cert(path: &std::path::Path) -> Result<Client> {
        let pem = std::fs::read(path)
            .with_context(|| format!("Failed to read client certificate {}", path.display()))?;
        let identity = reqwest::Identity::from_pem(&pem).with_context(|| {
            format!(
                "Client certificate {} must hold a PEM certificate and private key",
                path.display()
            )
        })?;
        Self::client_builder()
            .identity(identity)
            .build()
            .context("Failed to build Claude HTTP client")
    }

    /// A non-streaming response sends nothing until generation ends, and
    /// some NAT and VPN relays leave keepalive probes unanswered.  reqwest's
    /// default keepalive and 30s TCP_USER_TIMEOUT then abort a live request,
    /// which is resent (and billed) in full.
    fn client_builder() -> reqwest::ClientBuilder {
        let builder = Client::builder().tcp_keepalive(None);
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        let builder = builder.tcp_user_timeout(None);
        builder
    }

    pub fn default_base_url() -> String {
        std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .map(|u| format!("{}/v1/messages", u.trim_end_matches('/')))
            .unwrap_or_else(|| "https://api.anthropic.com/v1/messages".to_string())
    }

    fn parse_env_headers() -> std::collections::HashMap<String, String> {
        let mut headers = std::collections::HashMap::new();
        if let Ok(raw) = std::env::var("ANTHROPIC_CUSTOM_HEADERS") {
            for line in raw.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let k = k.trim();
                    let v = v.trim();
                    if !k.is_empty() {
                        headers.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
        headers
    }

    async fn post_request(&self, body: &ClaudeRequest) -> Result<ClaudeResponse> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-api-key",
            self.api_key.parse().context("Invalid API key format")?,
        );
        headers.insert(
            "anthropic-version",
            "2023-06-01"
                .parse()
                .context("Invalid anthropic-version header")?,
        );
        headers.insert(
            "content-type",
            "application/json"
                .parse()
                .context("Invalid content-type header")?,
        );

        for (name, value) in &self.extra_headers {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .context("Invalid extra header name")?,
                value.parse().context("Invalid extra header value")?,
            );
        }

        let res = match self
            .client
            .post(&self.base_url)
            .headers(headers)
            .json(body)
            .send()
            .await
        {
            Ok(res) => res,
            Err(e) => return Err(transport_error("Claude", e)),
        };

        let status = res.status();

        if status.is_success() {
            let body_text = if body.stream && is_event_stream(&res) {
                collect_stream(res).await?
            } else {
                res.text().await.map_err(|e| transport_error("Claude", e))?
            };
            let response: ClaudeResponse =
                serde_json::from_str(&body_text).context("Failed to parse Claude API response")?;

            debug!(
                "Claude response received. Tokens: in={}, out={}, cache_read={} cache_write={}",
                response.usage.input_tokens,
                response.usage.output_tokens,
                response.usage.cache_read_input_tokens.unwrap_or(0),
                response.usage.cache_creation_input_tokens.unwrap_or(0),
            );

            Ok(response)
        } else {
            let retry_after_duration = retry_after_header(res.headers());

            let error_body = res
                .text()
                .await
                .map(|t| loggable_body(&t))
                .unwrap_or_else(|_| "Unknown error".to_string());

            Err(status_error(status, retry_after_duration, error_body))?
        }
    }
}

/// Reads an event-stream reply and returns the message it rebuilds, as
/// JSON text for the same decoding a plain reply goes through.  A body
/// that ends before message_stop lost the generation on the way and is
/// transient, like a dropped plain body; a stream that breaks the format
/// is fatal, like a plain body that does not parse.
async fn collect_stream(res: reqwest::Response) -> Result<String> {
    let mut stream = MessageStream::new();
    match read_events(res, |event| stream.on_event(event)).await {
        Ok(StreamEnd::Terminal) => {}
        Ok(StreamEnd::Eof) => {
            let detail = format!(
                "stream ended in state {} before message_stop",
                stream.state_name()
            );
            tracing::error!(
                "{}Claude request failed (transport): {}",
                crate::ai::get_log_prefix(),
                detail
            );
            return Err(ClaudeError::TransientError(TRANSPORT_RETRY_AFTER, detail).into());
        }
        Err(ReadError::Transport(e)) => return Err(transport_error("Claude", e)),
        Err(ReadError::Framing(e)) => {
            return Err(anyhow::anyhow!("Malformed Claude event stream: {e}"));
        }
        Err(ReadError::Handler(StreamError::Upstream {
            error_type,
            message,
        })) => {
            let detail = loggable_body(&format!("{error_type}: {message}"));
            return Err(status_error(stream_error_status(&error_type), None, detail).into());
        }
        Err(ReadError::Handler(e)) => {
            return Err(anyhow::anyhow!(
                "Malformed Claude event stream: {}",
                redact_secret(&e.to_string())
            ));
        }
    }
    let document = stream
        .into_document()
        .context("Claude event stream ended without a message")?;
    serde_json::to_string(&document).context("Failed to serialize the rebuilt Claude message")
}

/// The HTTP status the API documents for an error type, which an error
/// event inside a stream reports in place of a status.  A type this build
/// does not know is taken as a server error: it arrived after the request
/// was accepted, so it is not something the request did.
fn stream_error_status(error_type: &str) -> reqwest::StatusCode {
    use reqwest::StatusCode;
    match error_type {
        "invalid_request_error" => StatusCode::BAD_REQUEST,
        "authentication_error" => StatusCode::UNAUTHORIZED,
        "billing_error" => StatusCode::PAYMENT_REQUIRED,
        "permission_error" => StatusCode::FORBIDDEN,
        "not_found_error" => StatusCode::NOT_FOUND,
        "request_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "rate_limit_error" => StatusCode::TOO_MANY_REQUESTS,
        "overloaded_error" => StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Types an error status by what retrying can do about it.  `error_body`
/// is the redacted, shortened body that came with it.
pub(crate) fn status_error(
    status: reqwest::StatusCode,
    retry_after_duration: Option<Duration>,
    error_body: String,
) -> ClaudeError {
    match status.as_u16() {
        429 => {
            // Rate limit - use parsed retry-after or default to 60s
            let retry_after = retry_after_duration.unwrap_or(Duration::from_secs(60));
            ClaudeError::RateLimitExceeded {
                retry_after,
                detail: error_body,
            }
        }
        500..=599 => {
            // Overloaded / Server Error - use retry-after or exponential backoff
            let retry_after = retry_after_duration.unwrap_or(Duration::from_secs(0));
            ClaudeError::OverloadedError {
                retry_after,
                detail: error_body,
            }
        }
        400 => ClaudeError::InvalidRequest(error_body),
        401 | 403 => ClaudeError::AuthenticationError(error_body),
        _ => ClaudeError::ApiError(status, error_body),
    }
}

// --- Translation Functions ---

pub fn translate_ai_request(
    request: &AiRequest,
    enable_caching: bool,
    max_tokens: u32,
    thinking: Option<String>,
    effort: Option<String>,
) -> Result<ClaudeRequest> {
    let mut messages = Vec::new();
    let mut system_blocks = Vec::new();

    // Extract system prompt from the explicit system field
    if let Some(system_text) = &request.system {
        system_blocks.push(SystemBlock {
            block_type: "text".to_string(),
            text: system_text.clone(),
            cache_control: None, // Will be set later if caching is enabled
        });
    }

    // Inject strict JSON formatting instruction if requested
    if let Some(instruction) = request
        .response_format
        .as_ref()
        .and_then(|f| f.format_json_schema_instruction())
    {
        if let Some(last_block) = system_blocks.last_mut() {
            if last_block.block_type == "text" {
                last_block.text.push_str("\n\n");
                last_block.text.push_str(&instruction);
            } else {
                system_blocks.push(SystemBlock {
                    block_type: "text".to_string(),
                    text: instruction,
                    cache_control: None,
                });
            }
        } else {
            system_blocks.push(SystemBlock {
                block_type: "text".to_string(),
                text: instruction,
                cache_control: None,
            });
        }
    }

    // Translate messages
    for msg in &request.messages {
        match msg.role {
            AiRole::System => {
                // System messages in messages array (for backward compatibility)
                // Add to system blocks
                if let Some(content) = &msg.content {
                    system_blocks.push(SystemBlock {
                        block_type: "text".to_string(),
                        text: content.clone(),
                        cache_control: None,
                    });
                }
            }
            AiRole::User => {
                let content = vec![ClaudeContent::Text {
                    text: msg.content.clone().unwrap_or_default(),
                    cache_control: None,
                }];
                messages.push(ClaudeMessage {
                    role: "user".to_string(),
                    content,
                });
            }
            AiRole::Assistant => {
                let mut content = Vec::new();

                // Add text content if present
                if let Some(text) = &msg.content {
                    content.push(ClaudeContent::Text {
                        text: text.clone(),
                        cache_control: None,
                    });
                }

                // Add thinking content if present
                if let (Some(thinking), Some(signature)) = (&msg.thought, &msg.thought_signature) {
                    content.push(ClaudeContent::Thinking {
                        thinking: thinking.clone(),
                        signature: signature.clone(),
                        cache_control: None,
                    });
                }

                // Add tool calls as tool_use blocks
                if let Some(tool_calls) = &msg.tool_calls {
                    for call in tool_calls {
                        content.push(ClaudeContent::ToolUse {
                            id: call.id.clone(),
                            name: call.function_name.clone(),
                            input: call.arguments.clone(),
                        });
                    }
                }

                messages.push(ClaudeMessage {
                    role: "assistant".to_string(),
                    content,
                });
            }
            AiRole::Tool => {
                // Tool results become user messages with tool_result content blocks
                let tool_call_id = msg
                    .tool_call_id
                    .as_ref()
                    .context("Tool message missing tool_call_id")?;

                let content = vec![ClaudeContent::ToolResult {
                    tool_use_id: tool_call_id.clone(),
                    content: msg.content.clone().unwrap_or_else(|| "{}".to_string()),
                    is_error: None,
                    cache_control: None,
                }];

                messages.push(ClaudeMessage {
                    role: "user".to_string(),
                    content,
                });
            }
        }
    }

    // Translate tools
    let tools = request.tools.as_ref().map(|t| {
        t.iter()
            .map(|tool| ClaudeTool {
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.parameters.clone(),
                cache_control: None, // Will be set later if caching is enabled
            })
            .collect()
    });

    // Build the request
    let mut claude_request = ClaudeRequest {
        model: String::new(), // Will be set by the client
        messages,
        max_tokens,
        system: if system_blocks.is_empty() {
            None
        } else {
            Some(system_blocks)
        },
        tools,
        thinking: thinking.map(|thinking_type| ThinkingConfig { thinking_type }),
        output_config: effort.map(|effort| OutputConfig { effort }),
        stream: false,
    };

    // Apply cache control if enabled
    if enable_caching {
        apply_cache_control(&mut claude_request);
    }

    Ok(claude_request)
}

pub fn apply_cache_control(request: &mut ClaudeRequest) {
    // Mark last system block for caching
    if let Some(system) = &mut request.system
        && let Some(last_block) = system.last_mut()
    {
        last_block.cache_control = Some(CacheControl {
            cache_type: "ephemeral".to_string(),
        });
    }

    // Mark last tool for caching (if tools exist)
    if let Some(tools) = &mut request.tools
        && let Some(last_tool) = tools.last_mut()
    {
        last_tool.cache_control = Some(CacheControl {
            cache_type: "ephemeral".to_string(),
        });
    }

    // Mark last content for caching
    if let Some(message) = request.messages.last_mut()
        && let Some(content) = message.content.last_mut()
        && let ClaudeContent::Text { cache_control, .. }
        | ClaudeContent::Thinking { cache_control, .. }
        | ClaudeContent::ToolResult { cache_control, .. } = content
    {
        *cache_control = Some(CacheControl {
            cache_type: "ephemeral".to_string(),
        });
    }
}

pub fn translate_ai_response(resp: &ClaudeResponse) -> Result<AiResponse> {
    let mut thought_signature = String::new();
    let mut thought_is_signed = true;
    let mut content = String::new();
    let mut thought = String::new();
    let mut tool_calls = Vec::new();

    for block in &resp.content {
        match block {
            ClaudeContent::Text { text, .. } => {
                content.push_str(text);
            }
            ClaudeContent::Thinking {
                thinking,
                signature,
                ..
            } => {
                thought.push_str(thinking);
                if signature.is_empty() {
                    thought_is_signed = false;
                }
                thought_signature.push_str(signature);
            }
            ClaudeContent::ToolUse { id, name, input } => {
                tool_calls.push(ToolCall {
                    id: id.clone(),
                    function_name: name.clone(),
                    arguments: input.clone(),
                    thought_signature: None,
                });
            }
            ClaudeContent::ToolResult { .. } => {
                // Tool results shouldn't appear in responses, but skip if they do
            }
        }
    }

    let cache_read = resp.usage.cache_read_input_tokens.unwrap_or(0);
    let cache_write = resp.usage.cache_creation_input_tokens.unwrap_or(0);
    let total_input = resp.usage.input_tokens + cache_read + cache_write;
    let usage = AiUsage {
        prompt_tokens: total_input as usize,
        completion_tokens: resp.usage.output_tokens as usize,
        total_tokens: (total_input + resp.usage.output_tokens) as usize,
        reasoning_tokens: None,
        cached_tokens: if cache_read > 0 {
            Some(cache_read as usize)
        } else {
            None
        },
    };

    let truncated = resp
        .stop_reason
        .as_ref()
        .map(|r| r == "max_tokens")
        .unwrap_or(false);

    if truncated {
        tracing::warn!(
            "{}Claude response truncated due to max_tokens.",
            crate::ai::get_log_prefix()
        );
    }

    Ok(AiResponse {
        content: if content.is_empty() {
            None
        } else {
            Some(content)
        },
        thought: if thought.is_empty() {
            None
        } else {
            Some(thought)
        },
        // A signature authenticates the text of the block it came with, and
        // the caller replays the whole merged thought under it, so any
        // unsigned block in the response makes the merged signature unusable.
        thought_signature: if thought_signature.is_empty() || !thought_is_signed {
            None
        } else {
            Some(thought_signature)
        },
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
        usage: Some(usage),
        truncated,
    })
}

// --- AiProvider Implementation ---

#[async_trait]
impl AiProvider for ClaudeClient {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        // 1. Translate generic request to Claude format
        let mut claude_req = translate_ai_request(
            &request,
            self.enable_caching,
            self.max_tokens,
            self.thinking.clone(),
            self.effort.clone(),
        )?;

        // 2. Set the model
        claude_req.model = self.model.clone();
        claude_req.stream = self.stream;

        // 3. Make API call
        let response = self.post_request(&claude_req).await?;

        // 4. Translate response back to generic format
        translate_ai_response(&response)
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: self.model.clone(),
            context_window_size: 200_000, // Claude 3.5 Sonnet context window
        }
    }

    fn cache_identity(&self) -> String {
        // max_tokens is what truncates a response, so a raised limit has to
        // miss the entry recorded under the lower one rather than replay it.
        // base_url separates two endpoints serving the same model name.
        let max_tokens = self.max_tokens.to_string();
        crate::ai::cache_identity_with(
            &self.model,
            &[
                ("thinking", self.thinking.as_deref()),
                ("effort", self.effort.as_deref()),
                ("max_tokens", Some(max_tokens.as_str())),
                ("base_url", Some(self.base_url.as_str())),
            ],
        )
    }

    // Optional caching methods - implement as no-ops for now
}

// --- StdioClaudeClient for IPC ---

// The registry and writer are process-wide, so holding them in fields would
// only cache what the accessors already return.
pub struct StdioClaudeClient;

impl StdioClaudeClient {
    pub fn new() -> Self {
        Self
    }
}

impl Default for StdioClaudeClient {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AiProvider for StdioClaudeClient {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        crate::ai::ensure_stdin_reader();

        let registry = crate::ai::ipc_registry();
        let tx_id = registry.next_id();
        let envelope = serde_json::json!({
            "type": "ai_request",
            "tx_id": tx_id,
            "payload": request
        });

        let line = serde_json::to_string(&envelope)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        registry.register(tx_id, tx).await?;

        crate::ai::ipc_writer().write_line(&line).await?;

        match rx.await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(remote_err)) => Err(remote_err.into()),
            Err(_) => Err(anyhow::anyhow!(
                "IPC channel disconnected waiting for response"
            )),
        }
    }

    fn handles_warm_turn_gate(&self) -> bool {
        true
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: "stdio-claude".to_string(),
            context_window_size: 200_000,
        }
    }

    async fn forget(&self, request: &AiRequest) {
        crate::ai::ipc_forget(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::test_http;
    use crate::ai::{
        AiErrorClass, AiMessage, AiRequest, AiRole, AiTool, ClassifyAiError, DEFAULT_RETRY_AFTER,
        ToolCall,
    };
    use serde_json::{Value, json};

    #[test]
    fn cache_identity_tracks_the_knobs_outside_the_request() {
        let client = |max_tokens, base_url: &str| {
            ClaudeClient::new(
                "claude-opus-4-7".to_string(),
                false,
                max_tokens,
                base_url.to_string(),
                None,
                None,
                None,
            )
            .unwrap()
        };
        let base = client(4096, "https://example.invalid/v1/messages");
        assert_ne!(
            base.cache_identity(),
            client(65536, "https://example.invalid/v1/messages").cache_identity(),
            "a raised max_tokens must not replay the truncated response"
        );
        assert_ne!(
            base.cache_identity(),
            client(4096, "https://proxy.invalid/v1/messages").cache_identity(),
            "a changed base_url must not replay the old endpoint's response"
        );
    }

    fn client_cert_file(contents: &str) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file
    }

    fn client_with_cert(path: &std::path::Path) -> Result<ClaudeClient> {
        ClaudeClient::new(
            "claude-opus-4-7".to_string(),
            false,
            4096,
            "https://example.invalid/v1/messages".to_string(),
            None,
            None,
            Some(path),
        )
    }

    #[test]
    fn client_cert_loads_a_combined_cert_and_key_pem() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let pem = format!("{}{}", cert.cert.pem(), cert.signing_key.serialize_pem());
        let file = client_cert_file(&pem);
        client_with_cert(file.path()).unwrap();
    }

    #[test]
    fn client_cert_without_a_key_is_rejected() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let file = client_cert_file(&cert.cert.pem());
        let Err(err) = client_with_cert(file.path()) else {
            panic!("a certificate without its private key must be rejected");
        };
        assert!(format!("{err:#}").contains("private key"), "{err:#}");
    }

    #[test]
    fn missing_client_cert_names_the_path() {
        let Err(err) = client_with_cert(std::path::Path::new("/nonexistent/cert.pem")) else {
            panic!("a missing certificate file must be rejected");
        };
        assert!(
            format!("{err:#}").contains("/nonexistent/cert.pem"),
            "{err:#}"
        );
    }

    fn make_request(messages: Vec<AiMessage>) -> AiRequest {
        AiRequest {
            system: None,
            messages,
            tools: None,
            temperature: None,
            response_format: None,
            context_tag: None,
            reasoning_effort: None,
            conversation_id: None,
        }
    }

    #[test]
    fn test_claude_error_classification() {
        let cases = [
            (
                ClaudeError::RateLimitExceeded {
                    retry_after: Duration::from_secs(7),
                    detail: "slow down".to_string(),
                },
                AiErrorClass::RateLimit {
                    retry_after: Duration::from_secs(7),
                },
            ),
            (
                ClaudeError::OverloadedError {
                    retry_after: Duration::from_secs(11),
                    detail: String::new(),
                },
                AiErrorClass::Transient {
                    retry_after: Duration::from_secs(11),
                },
            ),
            (
                ClaudeError::InvalidRequest("bad request".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                ClaudeError::AuthenticationError("bad key".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                ClaudeError::ApiError(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable".to_string(),
                ),
                AiErrorClass::Transient {
                    retry_after: DEFAULT_RETRY_AFTER,
                },
            ),
            (
                ClaudeError::ApiError(reqwest::StatusCode::BAD_REQUEST, "bad request".to_string()),
                AiErrorClass::Fatal,
            ),
            (
                ClaudeError::TransientError(
                    Duration::from_secs(30),
                    "connection reset".to_string(),
                ),
                AiErrorClass::Transient {
                    retry_after: Duration::from_secs(30),
                },
            ),
        ];

        for (err, expected) in cases {
            assert_eq!(err.ai_error_class(), expected);
            assert_eq!(
                crate::ai::classify_ai_error(&anyhow::Error::from(err)),
                expected
            );
        }
    }

    fn local_client(base_url: &str) -> ClaudeClient {
        ClaudeClient {
            api_key: "test-key".to_string(),
            model: "claude-test".to_string(),
            client: test_http::test_client(),
            enable_caching: false,
            max_tokens: 1024,
            base_url: base_url.to_string(),
            thinking: None,
            effort: None,
            extra_headers: std::collections::HashMap::new(),
            stream: false,
        }
    }

    fn hello_request() -> ClaudeRequest {
        translate_ai_request(
            &make_request(vec![AiMessage {
                role: AiRole::User,
                content: Some("hi".to_string()),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            }]),
            false,
            1024,
            None,
            None,
        )
        .unwrap()
    }

    async fn post_to(url: &str) -> Result<ClaudeResponse> {
        tokio::time::timeout(
            test_http::TEST_TIMEOUT,
            local_client(url).post_request(&hello_request()),
        )
        .await
        .expect("request did not complete in time")
    }

    async fn error_for(response: Vec<u8>) -> anyhow::Error {
        let server = test_http::serve(response).await;
        let err = post_to(&server.url).await.expect_err("request should fail");
        server.finish().await;
        err
    }

    fn transient_message(err: &anyhow::Error) -> &str {
        match err.downcast_ref::<ClaudeError>() {
            Some(ClaudeError::TransientError(retry_after, msg)) => {
                assert_eq!(*retry_after, TRANSPORT_RETRY_AFTER);
                msg
            }
            _ => panic!("expected ClaudeError::TransientError, got: {err:#}"),
        }
    }

    #[tokio::test]
    async fn test_valid_response_succeeds() {
        let server = test_http::serve(test_http::complete(
            "200 OK",
            "",
            r#"{"id":"msg_1","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ))
        .await;
        let response = post_to(&server.url).await.expect("request should succeed");
        server.finish().await;
        assert_eq!(response.id, "msg_1");
    }

    #[tokio::test]
    async fn test_body_dropped_mid_response_is_transient() {
        let err = error_for(test_http::truncated("200 OK", "", r#"{"id":"msg_"#)).await;
        assert!(
            matches!(
                crate::ai::classify_ai_error(&err),
                AiErrorClass::Transient { .. }
            ),
            "{err:#}"
        );
        let msg = transient_message(&err);
        assert!(msg.contains(test_http::BODY_READ_FAILURE), "{msg}");
    }

    #[tokio::test]
    async fn test_connection_refused_is_transient() {
        let port = test_http::RefusedPort::new();
        let err = post_to(&port.url).await.expect_err("request should fail");
        assert!(
            matches!(
                crate::ai::classify_ai_error(&err),
                AiErrorClass::Transient { .. }
            ),
            "{err:#}"
        );
        let msg = transient_message(&err);
        assert!(msg.contains("error sending request"), "{msg}");
    }

    #[tokio::test]
    async fn test_transport_error_is_transient_and_redacted() {
        let port = test_http::RefusedPort::new();
        let e = test_http::test_client()
            .get(format!("{}/?key=hunter2", port.url))
            .send()
            .await
            .expect_err("connect should fail");
        let raw = e.to_string();
        assert!(raw.contains("hunter2"), "{raw}");
        let err = transport_error("Claude", e);
        assert_eq!(
            crate::ai::classify_ai_error(&err),
            AiErrorClass::Transient {
                retry_after: TRANSPORT_RETRY_AFTER
            }
        );
        let msg = format!("{err:#}");
        assert!(!msg.contains("hunter2"), "{msg}");
    }

    #[tokio::test]
    async fn test_redirect_loop_stays_fatal() {
        let server = test_http::RedirectLoop::start().await;
        let err = post_to(server.url())
            .await
            .expect_err("request should fail");
        assert_eq!(
            crate::ai::classify_ai_error(&err),
            AiErrorClass::Fatal,
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("redirect"), "{err:#}");
    }

    #[tokio::test]
    async fn test_invalid_url_stays_fatal() {
        let err = post_to("not a url").await.expect_err("request should fail");
        assert_eq!(crate::ai::classify_ai_error(&err), AiErrorClass::Fatal);
    }

    #[tokio::test]
    async fn test_invalid_json_stays_fatal() {
        let err = error_for(test_http::complete("200 OK", "", "not json")).await;
        assert_eq!(crate::ai::classify_ai_error(&err), AiErrorClass::Fatal);
    }

    #[tokio::test]
    async fn test_truncated_400_stays_fatal() {
        let err = error_for(test_http::truncated("400 Bad Request", "", r#"{"error":"#)).await;
        assert_eq!(crate::ai::classify_ai_error(&err), AiErrorClass::Fatal);
        assert!(
            matches!(
                err.downcast_ref::<ClaudeError>(),
                Some(ClaudeError::InvalidRequest(_))
            ),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn test_retry_after_is_capped() {
        let cap = crate::ai::quota::MAX_RETRY_AFTER;
        let cases = [
            (
                "429 Too Many Requests",
                "Retry-After: 18446744073709551615\r\n",
                AiErrorClass::RateLimit { retry_after: cap },
            ),
            (
                "503 Service Unavailable",
                "Retry-After: 18446744073709551615\r\n",
                AiErrorClass::Transient { retry_after: cap },
            ),
            (
                "429 Too Many Requests",
                "Retry-After: 7\r\n",
                AiErrorClass::RateLimit {
                    retry_after: Duration::from_secs(7),
                },
            ),
        ];
        for (status, header, expected) in cases {
            let err = error_for(test_http::complete(status, header, "{}")).await;
            assert_eq!(
                crate::ai::classify_ai_error(&err),
                expected,
                "{status} {header}: {err:#}"
            );
        }
    }

    /// A 429 is the answer that says which quota was hit, so its body has to
    /// survive into the error that the quota manager logs.
    #[tokio::test]
    async fn test_rate_limit_body_is_kept_and_redacted() {
        let err = error_for(test_http::complete(
            "429 Too Many Requests",
            "",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Number of request tokens has exceeded your per-minute rate limit (token=abc123)"}}"#,
        ))
        .await;

        assert_eq!(
            crate::ai::classify_ai_error(&err),
            AiErrorClass::RateLimit {
                retry_after: Duration::from_secs(60)
            }
        );
        let detail = crate::ai::classify_ai_error_detail(&err).expect("detail");
        assert!(
            detail.contains("Number of request tokens has exceeded"),
            "{detail}"
        );
        assert!(detail.contains("token=[REDACTED]"), "{detail}");
        assert!(!detail.contains("abc123"), "{detail}");
        assert!(
            format!("{err:#}").contains("Number of request tokens has exceeded"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn test_overloaded_body_is_kept() {
        let err = error_for(test_http::complete(
            "503 Service Unavailable",
            "",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"upstream capacity"}}"#,
        ))
        .await;

        assert_eq!(
            crate::ai::classify_ai_error(&err),
            AiErrorClass::Transient {
                retry_after: Duration::ZERO
            }
        );
        let detail = crate::ai::classify_ai_error_detail(&err).expect("detail");
        assert!(detail.contains("upstream capacity"), "{detail}");
    }

    /// A reply as the Messages API returns it without streaming: thinking,
    /// text and a tool call.
    const PLAIN_MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[{"type":"thinking","thinking":"Let me look.","signature":"sig=="},{"type":"text","text":"Reading the file."},{"type":"tool_use","id":"toolu_1","name":"read_file","input":{"path":"a.rs"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":42,"cache_creation_input_tokens":3,"cache_read_input_tokens":5}}"#;

    /// The same reply as the API streams it.
    const STREAMED_MESSAGE: &[(&str, &str)] = &[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":1,"cache_creation_input_tokens":3,"cache_read_input_tokens":5}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        ),
        ("ping", r#"{"type":"ping"}"#),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"look."}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig=="}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading "}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"the file."}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":".rs\"}"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":2}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ];

    fn event_stream(events: &[(&str, &str)]) -> String {
        events
            .iter()
            .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
            .collect()
    }

    fn streamed_request() -> ClaudeRequest {
        let mut request = hello_request();
        request.stream = true;
        request
    }

    async fn post_streamed(reply: Vec<u8>) -> Result<ClaudeResponse> {
        let server = test_http::serve(reply).await;
        let result = tokio::time::timeout(
            test_http::TEST_TIMEOUT,
            local_client(&server.url).post_request(&streamed_request()),
        )
        .await
        .expect("request did not complete in time");
        server.finish().await;
        result
    }

    fn translated(response: Result<ClaudeResponse>) -> Value {
        serde_json::to_value(translate_ai_response(&response.unwrap()).unwrap()).unwrap()
    }

    /// A streamed reply reaches the stage as exactly the response the
    /// plain reply does.
    #[tokio::test]
    async fn test_a_streamed_reply_matches_the_plain_one() {
        let plain = post_streamed(test_http::complete("200 OK", "", PLAIN_MESSAGE)).await;
        let streamed = post_streamed(test_http::sse(&event_stream(STREAMED_MESSAGE))).await;
        let plain_wire = serde_json::to_value(plain.as_ref().unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(streamed.as_ref().unwrap()).unwrap(),
            plain_wire
        );
        assert_eq!(translated(streamed), translated(plain));
    }

    /// The flag reaches the wire only when enabled, and is the only
    /// difference between the two requests.
    #[tokio::test]
    async fn test_stream_flag_reaches_the_request_only_when_enabled() {
        let (server, bodies) = test_http::serve_sequence(vec![
            test_http::complete("200 OK", "", PLAIN_MESSAGE),
            test_http::sse(&event_stream(STREAMED_MESSAGE)),
        ])
        .await;
        let request = make_request(vec![AiMessage {
            role: AiRole::User,
            content: Some("hi".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }]);
        let plain = local_client(&server.url)
            .generate_content(request.clone())
            .await
            .unwrap();
        let streamed = local_client(&server.url)
            .with_stream(true)
            .generate_content(request)
            .await
            .unwrap();
        server.finish().await;

        assert_eq!(
            serde_json::to_value(&streamed).unwrap(),
            serde_json::to_value(&plain).unwrap()
        );
        let bodies = bodies.lock().unwrap();
        let plain_body: Value = serde_json::from_str(&bodies[0]).unwrap();
        let mut streamed_body: Value = serde_json::from_str(&bodies[1]).unwrap();
        assert!(plain_body.get("stream").is_none());
        assert_eq!(streamed_body["stream"], true);
        streamed_body.as_object_mut().unwrap().remove("stream");
        assert_eq!(streamed_body, plain_body);
    }

    #[tokio::test]
    async fn test_a_plain_reply_to_a_streamed_request_is_accepted() {
        let response = post_streamed(test_http::complete("200 OK", "", PLAIN_MESSAGE))
            .await
            .unwrap();
        assert_eq!(response.id, "msg_1");
    }

    #[tokio::test]
    async fn test_a_stream_cut_before_message_stop_is_transient() {
        let cut = event_stream(&STREAMED_MESSAGE[..12]);
        let err = post_streamed(test_http::sse(&cut))
            .await
            .expect_err("a cut stream fails");
        let msg = transient_message(&err);
        assert!(
            msg.contains("stream ended in state InBlock before message_stop"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn test_a_stream_whose_connection_drops_is_transient() {
        let reply = test_http::truncated_with_type(
            "200 OK",
            "text/event-stream",
            "",
            &event_stream(&STREAMED_MESSAGE[..5]),
        );
        let err = post_streamed(reply)
            .await
            .expect_err("a dropped stream fails");
        let msg = transient_message(&err);
        assert!(msg.contains(test_http::BODY_READ_FAILURE), "{msg}");
    }

    #[tokio::test]
    async fn test_an_error_event_is_classified_like_its_status() {
        let cases = [
            ("overloaded_error", "transient"),
            ("api_error", "transient"),
            ("some_future_error", "transient"),
            ("rate_limit_error", "rate limit"),
            ("invalid_request_error", "fatal"),
            ("authentication_error", "fatal"),
            ("billing_error", "fatal"),
        ];
        for (error_type, expected) in cases {
            let error = format!(
                r#"{{"type":"error","error":{{"type":"{error_type}","message":"went wrong"}}}}"#
            );
            let body = event_stream(&[STREAMED_MESSAGE[0], ("error", &error)]);
            let err = post_streamed(test_http::sse(&body))
                .await
                .expect_err("an error event fails");
            let class = crate::ai::classify_ai_error(&err);
            let matches = match expected {
                "transient" => matches!(class, AiErrorClass::Transient { .. }),
                "rate limit" => matches!(class, AiErrorClass::RateLimit { .. }),
                _ => matches!(class, AiErrorClass::Fatal),
            };
            assert!(matches, "{error_type}: {class:?} for {err:#}");
            assert!(format!("{err:#}").contains("went wrong"), "{err:#}");
        }
    }

    #[tokio::test]
    async fn test_a_malformed_stream_is_fatal() {
        let cases: [&[(&str, &str)]; 4] = [
            &[("message_start", "not json")],
            &[("message_stop", r#"{"type":"message_stop"}"#)],
            &[
                STREAMED_MESSAGE[0],
                STREAMED_MESSAGE[1],
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}"#,
                ),
            ],
            &[
                STREAMED_MESSAGE[0],
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":3,"content_block":{"type":"text","text":""}}"#,
                ),
            ],
        ];
        for events in cases {
            let err = post_streamed(test_http::sse(&event_stream(events)))
                .await
                .expect_err("a malformed stream fails");
            assert!(
                matches!(crate::ai::classify_ai_error(&err), AiErrorClass::Fatal),
                "{err:#}"
            );
            assert!(
                format!("{err:#}").contains("Malformed Claude event stream"),
                "{err:#}"
            );
        }
    }

    /// A tool call cut off by max_tokens reaches the session as a
    /// truncated reply, which it already handles, rather than as a broken
    /// stream.
    #[tokio::test]
    async fn test_a_tool_call_cut_by_max_tokens_is_truncated() {
        let mut events = STREAMED_MESSAGE[..14].to_vec();
        events.push((
            "content_block_stop",
            r#"{"type":"content_block_stop","index":2}"#,
        ));
        events.push((
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":1024}}"#,
        ));
        events.push(("message_stop", r#"{"type":"message_stop"}"#));
        let response = post_streamed(test_http::sse(&event_stream(&events)))
            .await
            .unwrap();
        let translated = translate_ai_response(&response).unwrap();
        assert!(translated.truncated);
    }

    #[test]
    fn test_stream_is_omitted_from_a_request_that_does_not_stream() {
        let body = serde_json::to_value(hello_request()).unwrap();
        assert!(body.get("stream").is_none());
        let body = serde_json::to_value(streamed_request()).unwrap();
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn test_stream_stays_out_of_the_cache_identity() {
        let plain = local_client("http://localhost");
        let streamed = local_client("http://localhost").with_stream(true);
        assert_eq!(plain.cache_identity(), streamed.cache_identity());
    }

    #[test]
    fn test_loggable_body_is_cut_on_a_character_boundary() {
        let body = "é".repeat(ERROR_BODY_LIMIT + 100);
        let shortened = loggable_body(&body);
        assert!(shortened.ends_with("..."), "{shortened}");
        assert_eq!(
            shortened.trim_end_matches('.').chars().count(),
            ERROR_BODY_LIMIT
        );
        assert!(shortened.len() < body.len());
    }

    #[test]
    fn test_loggable_body_keeps_short_bodies_intact() {
        let body = r#"{"error":{"message":"busy"}}"#;
        assert_eq!(loggable_body(body), body);
    }

    // --- ThinkingConfig tests (Bug 1 regression) ---

    #[test]
    fn test_thinking_and_output_config_translation() {
        let req = make_request(vec![AiMessage {
            role: AiRole::User,
            content: Some("hi".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }]);

        let claude_req = translate_ai_request(&req, false, 4096, None, None).unwrap();
        assert!(claude_req.thinking.is_none());
        assert!(claude_req.output_config.is_none());
        let json = serde_json::to_value(&claude_req).unwrap();
        assert!(!json.as_object().unwrap().contains_key("thinking"));
        assert!(!json.as_object().unwrap().contains_key("output_config"));

        let claude_req =
            translate_ai_request(&req, false, 4096, Some("adaptive".to_string()), None).unwrap();
        assert_eq!(claude_req.thinking.unwrap().thinking_type, "adaptive");
        assert!(claude_req.output_config.is_none());

        // Effort alone must not emit a thinking object, which would lack
        // the "type" the API requires.
        let claude_req =
            translate_ai_request(&req, false, 4096, None, Some("high".to_string())).unwrap();
        assert!(claude_req.thinking.is_none());
        assert_eq!(claude_req.output_config.unwrap().effort, "high");

        let claude_req = translate_ai_request(
            &req,
            false,
            4096,
            Some("adaptive".to_string()),
            Some("xhigh".to_string()),
        )
        .unwrap();
        let json = serde_json::to_value(&claude_req).unwrap();
        assert_eq!(json["thinking"], serde_json::json!({"type": "adaptive"}));
        assert_eq!(
            json["output_config"],
            serde_json::json!({"effort": "xhigh"})
        );
    }

    // --- Request translation tests ---

    #[test]
    fn test_translate_system_and_user() -> Result<()> {
        let mut req = make_request(vec![AiMessage {
            role: AiRole::User,
            content: Some("Hello!".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }]);
        req.system = Some("You are helpful.".to_string());

        let claude_req = translate_ai_request(&req, false, 4096, None, None)?;

        let sys = claude_req.system.unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0].text, "You are helpful.");

        assert_eq!(claude_req.messages.len(), 1);
        assert_eq!(claude_req.messages[0].role, "user");
        assert_eq!(claude_req.messages[0].content.len(), 1);
        if let ClaudeContent::Text { text, .. } = &claude_req.messages[0].content[0] {
            assert_eq!(text, "Hello!");
        } else {
            panic!("Expected Text content");
        }

        Ok(())
    }

    #[test]
    fn test_translate_assistant_with_tool_calls() -> Result<()> {
        let req = make_request(vec![AiMessage {
            role: AiRole::Assistant,
            content: Some("Let me check.".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                function_name: "git_log".to_string(),
                arguments: json!({"n": 5}),
                thought_signature: None,
            }]),
            tool_call_id: None,
        }]);

        let claude_req = translate_ai_request(&req, false, 4096, None, None)?;
        let content = &claude_req.messages[0].content;
        assert_eq!(content.len(), 2);

        if let ClaudeContent::Text { text, .. } = &content[0] {
            assert_eq!(text, "Let me check.");
        } else {
            panic!("Expected Text block");
        }

        if let ClaudeContent::ToolUse { id, name, input } = &content[1] {
            assert_eq!(id, "call_1");
            assert_eq!(name, "git_log");
            assert_eq!(input, &json!({"n": 5}));
        } else {
            panic!("Expected ToolUse block");
        }

        Ok(())
    }

    #[test]
    fn test_translate_assistant_replays_thought_only_with_signature() -> Result<()> {
        // The history keeps the thought alongside a signature, or without
        // one when a gateway omitted it.  Only a signed thought may be
        // replayed: the API rejects an unsigned thinking block.
        let req = make_request(vec![
            AiMessage {
                role: AiRole::Assistant,
                content: None,
                thought: Some("Done.".to_string()),
                thought_signature: None,
                tool_calls: None,
                tool_call_id: None,
            },
            AiMessage {
                role: AiRole::Assistant,
                content: None,
                thought: Some("Still thinking.".to_string()),
                thought_signature: Some("sig_abc".to_string()),
                tool_calls: None,
                tool_call_id: None,
            },
        ]);

        let claude_req = translate_ai_request(&req, false, 4096, None, None)?;

        assert!(
            claude_req.messages[0].content.is_empty(),
            "an unsigned thought must not be replayed"
        );

        assert_eq!(claude_req.messages[1].content.len(), 1);
        if let ClaudeContent::Thinking {
            thinking,
            signature,
            ..
        } = &claude_req.messages[1].content[0]
        {
            assert_eq!(thinking, "Still thinking.");
            assert_eq!(signature, "sig_abc");
        } else {
            panic!("Expected Thinking block");
        }

        Ok(())
    }

    #[test]
    fn test_translate_tool_result() -> Result<()> {
        let req = make_request(vec![AiMessage {
            role: AiRole::Tool,
            content: Some("commit abc123".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
        }]);

        let claude_req = translate_ai_request(&req, false, 4096, None, None)?;
        assert_eq!(claude_req.messages.len(), 1);
        assert_eq!(claude_req.messages[0].role, "user");

        if let ClaudeContent::ToolResult {
            tool_use_id,
            content,
            ..
        } = &claude_req.messages[0].content[0]
        {
            assert_eq!(tool_use_id, "call_1");
            assert_eq!(content, "commit abc123");
        } else {
            panic!("Expected ToolResult block");
        }

        Ok(())
    }

    #[test]
    fn test_translate_tools() -> Result<()> {
        let mut req = make_request(vec![AiMessage {
            role: AiRole::User,
            content: Some("hi".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }]);
        req.tools = Some(vec![AiTool {
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }),
        }]);

        let claude_req = translate_ai_request(&req, false, 4096, None, None)?;
        let tools = claude_req.tools.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "read_file");
        assert_eq!(tools[0].description, "Read a file");

        Ok(())
    }

    // --- Response translation tests ---

    #[test]
    fn test_translate_response_text() -> Result<()> {
        let resp = ClaudeResponse {
            id: "msg_1".to_string(),
            content: vec![ClaudeContent::Text {
                text: "Hello!".to_string(),
                cache_control: None,
            }],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let ai_resp = translate_ai_response(&resp)?;
        assert_eq!(ai_resp.content.as_deref(), Some("Hello!"));
        assert!(ai_resp.thought.is_none());
        assert!(ai_resp.tool_calls.is_none());

        let usage = ai_resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);

        Ok(())
    }

    #[test]
    fn test_translate_response_tool_calls() -> Result<()> {
        let resp = ClaudeResponse {
            id: "msg_2".to_string(),
            content: vec![ClaudeContent::ToolUse {
                id: "call_1".to_string(),
                name: "git_log".to_string(),
                input: json!({"n": 5}),
            }],
            stop_reason: Some("tool_use".to_string()),
            usage: ClaudeUsage {
                input_tokens: 20,
                output_tokens: 10,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let ai_resp = translate_ai_response(&resp)?;
        assert!(ai_resp.content.is_none());
        let calls = ai_resp.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function_name, "git_log");
        assert_eq!(calls[0].arguments, json!({"n": 5}));

        Ok(())
    }

    #[test]
    fn test_translate_response_thinking() -> Result<()> {
        let resp = ClaudeResponse {
            id: "msg_3".to_string(),
            content: vec![
                ClaudeContent::Thinking {
                    thinking: "Let me think...".to_string(),
                    signature: "sig_abc".to_string(),
                    cache_control: None,
                },
                ClaudeContent::Text {
                    text: "Here's my answer.".to_string(),
                    cache_control: None,
                },
            ],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 30,
                output_tokens: 15,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let ai_resp = translate_ai_response(&resp)?;
        assert_eq!(ai_resp.content.as_deref(), Some("Here's my answer."));
        assert_eq!(ai_resp.thought.as_deref(), Some("Let me think..."));
        assert_eq!(ai_resp.thought_signature.as_deref(), Some("sig_abc"));

        Ok(())
    }

    #[test]
    fn test_parse_response_thinking_without_signature() -> Result<()> {
        // Anthropic-compatible gateways may return a thinking block without
        // the signature that api.anthropic.com always sets.
        let body = json!({
            "id": "msg_4",
            "content": [
                {"type": "thinking", "thinking": "Let me think..."},
                {"type": "text", "text": "Here's my answer."}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 30, "output_tokens": 15}
        });

        let resp: ClaudeResponse = serde_json::from_value(body)?;
        let ai_resp = translate_ai_response(&resp)?;
        assert_eq!(ai_resp.content.as_deref(), Some("Here's my answer."));
        assert_eq!(ai_resp.thought.as_deref(), Some("Let me think..."));
        assert_eq!(
            ai_resp.thought_signature, None,
            "an unsigned thinking block must not be replayed"
        );

        Ok(())
    }

    #[test]
    fn test_parse_response_mixed_signed_and_unsigned_thinking() -> Result<()> {
        // A signature only authenticates the block it was issued for, so a
        // signed block merged with an unsigned one cannot be replayed either.
        let body = json!({
            "id": "msg_5",
            "content": [
                {"type": "thinking", "thinking": "First. ", "signature": "sig_a"},
                {"type": "thinking", "thinking": "Second."},
                {"type": "text", "text": "Done."}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 30, "output_tokens": 15}
        });

        let resp: ClaudeResponse = serde_json::from_value(body)?;
        let ai_resp = translate_ai_response(&resp)?;
        assert_eq!(ai_resp.thought.as_deref(), Some("First. Second."));
        assert_eq!(
            ai_resp.thought_signature, None,
            "a partially signed thought must not be replayed"
        );

        Ok(())
    }

    #[test]
    fn test_translate_response_usage_with_cache() -> Result<()> {
        let resp = ClaudeResponse {
            id: "msg_4".to_string(),
            content: vec![ClaudeContent::Text {
                text: "ok".to_string(),
                cache_control: None,
            }],
            stop_reason: Some("end_turn".to_string()),
            usage: ClaudeUsage {
                input_tokens: 100,
                output_tokens: 50,
                cache_creation_input_tokens: Some(200),
                cache_read_input_tokens: Some(500),
            },
        };

        let ai_resp = translate_ai_response(&resp)?;
        let usage = ai_resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 800); // 100 + 500 + 200
        assert_eq!(usage.completion_tokens, 50);
        assert_eq!(usage.total_tokens, 850);
        assert_eq!(usage.cached_tokens, Some(500));

        Ok(())
    }

    #[test]
    fn test_translate_request_json_format() -> Result<()> {
        let mut req = make_request(vec![AiMessage {
            role: AiRole::User,
            content: Some("hi".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }]);
        req.response_format = Some(crate::ai::AiResponseFormat::Json { schema: None });

        let claude_req = translate_ai_request(&req, false, 4096, None, None)?;
        let sys = claude_req.system.unwrap();
        assert!(
            sys[0]
                .text
                .contains("MUST respond with ONLY a valid JSON object")
        );

        Ok(())
    }

    #[test]
    fn test_cache_control_toggle() -> Result<()> {
        let mut req = make_request(vec![AiMessage {
            role: AiRole::User,
            content: Some("Hello!".to_string()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        }]);
        req.system = Some("System prompt.".to_string());

        for enable_caching in [true, false] {
            let claude_req = translate_ai_request(&req, enable_caching, 4096, None, None)?;
            let sys = claude_req.system.unwrap();
            assert_eq!(sys.last().unwrap().cache_control.is_some(), enable_caching);

            let last_msg = claude_req.messages.last().unwrap();
            if let ClaudeContent::Text { cache_control, .. } = last_msg.content.last().unwrap() {
                assert_eq!(cache_control.is_some(), enable_caching);
            } else {
                panic!("Expected Text content");
            }
        }

        Ok(())
    }
}
