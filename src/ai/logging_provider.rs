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

//! A pass-through [`AiProvider`] decorator that logs each model turn — the
//! request that is sent and the response that comes back — at INFO level.
//!
//! This is the single, shared implementation of per-turn logging. The review
//! worker (`worker::prompts`) drives the same stage loop in both local-CLI and
//! daemon modes, and every model call funnels through `generate_content`, so
//! wrapping the provider here logs turns identically for both paths. It is
//! enabled by the `[ai] log_turns` setting and wired in at `src/local_review.rs`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use async_trait::async_trait;
use tracing::info;

use crate::ai::{
    AiProvider, AiRequest, AiResponse, AiResponseProvenance, CacheStats, ProviderCapabilities,
};

/// Wraps any [`AiProvider`], logging each request/response turn. All other
/// behaviour is delegated unchanged to the inner provider.
pub struct LoggingProvider {
    inner: Arc<dyn AiProvider>,
    turn: Arc<AtomicU64>,
}

impl LoggingProvider {
    pub fn new(inner: Arc<dyn AiProvider>) -> Self {
        Self {
            inner,
            turn: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[async_trait]
impl AiProvider for LoggingProvider {
    async fn prepare(&self) -> Result<()> {
        self.inner.prepare().await
    }

    async fn prepare_cache(&self) -> Result<()> {
        self.inner.prepare_cache().await
    }

    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        let turn = self.turn.fetch_add(1, Ordering::SeqCst) + 1;
        // The worker tags requests with their patch context (e.g. "[ps:0 p:1] ").
        let tag = request.context_tag.clone().unwrap_or_default();

        // Log the outgoing request (its most recent message).
        let n_msgs = request.messages.len();
        if let Some(last) = request.messages.last() {
            let role = format!("{:?}", last.role).to_lowercase();
            if let Some(tool_calls) = &last.tool_calls {
                let names: Vec<&str> = tool_calls
                    .iter()
                    .map(|t| t.function_name.as_str())
                    .collect();
                info!("{tag}→ Turn {turn} ({n_msgs} msgs): [{role}] tool_calls={names:?}");
            } else {
                let content = last.content.as_deref().unwrap_or("(no text content)");
                let preview: String = content.chars().take(300).collect();
                let ellipsis = if content.chars().count() > 300 {
                    "…"
                } else {
                    ""
                };
                info!("{tag}→ Turn {turn} ({n_msgs} msgs): [{role}] {preview}{ellipsis}");
            }
        }

        let response = self.inner.generate_content(request).await?;

        // Log the response: text, any tool calls, and token usage.
        if let Some(content) = &response.content {
            let preview: String = content.chars().take(500).collect();
            let ellipsis = if content.chars().count() > 500 {
                "…"
            } else {
                ""
            };
            info!("{tag}← Turn {turn} text: {preview}{ellipsis}");
        }
        if let Some(tool_calls) = &response.tool_calls {
            for call in tool_calls {
                let args = call.arguments.to_string();
                let preview: String = args.chars().take(200).collect();
                let ellipsis = if args.chars().count() > 200 {
                    "…"
                } else {
                    ""
                };
                info!(
                    "{tag}← Turn {turn} tool_call: {}({preview}{ellipsis})",
                    call.function_name
                );
            }
        }
        if let Some(usage) = &response.usage {
            info!(
                "{tag}← Turn {turn} tokens: in={} out={} total={} reasoning={:?} cached={}",
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens,
                usage.reasoning_tokens,
                usage.cached_tokens.unwrap_or(0)
            );
        }

        Ok(response)
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        self.inner.get_capabilities()
    }

    fn cache_identity(&self) -> String {
        self.inner.cache_identity()
    }

    fn cache_transport(&self) -> Option<&'static str> {
        self.inner.cache_transport()
    }

    fn response_model(&self, request: &AiRequest) -> String {
        self.inner.response_model(request)
    }

    fn response_provenance(&self, request: &AiRequest) -> Option<AiResponseProvenance> {
        self.inner.response_provenance(request)
    }

    fn cache_stats(&self) -> Option<CacheStats> {
        self.inner.cache_stats()
    }

    fn handles_active_budget(&self) -> bool {
        self.inner.handles_active_budget()
    }

    fn handles_dispatch_gate(&self) -> bool {
        self.inner.handles_dispatch_gate()
    }

    fn handles_request_telemetry(&self) -> bool {
        self.inner.handles_request_telemetry()
    }

    fn uses_agent_tools(&self) -> bool {
        self.inner.uses_agent_tools()
    }

    fn reports_agent_tool_usage(&self) -> bool {
        self.inner.reports_agent_tool_usage()
    }

    fn handles_warm_turn_gate(&self) -> bool {
        self.inner.handles_warm_turn_gate()
    }

    fn map_cached_inner(
        &self,
        decorator: &mut Option<crate::ai::AiProviderDecorator>,
    ) -> Option<Arc<dyn AiProvider>> {
        let rewrapped = self.inner.map_cached_inner(decorator)?;
        Some(Arc::new(Self {
            inner: rewrapped,
            turn: Arc::clone(&self.turn),
        }))
    }

    async fn checkpoint_conversation(
        &self,
        checkpoint: crate::ai::conversation::Checkpoint,
    ) -> anyhow::Result<()> {
        self.inner.checkpoint_conversation(checkpoint).await
    }

    fn close_conversation(&self, id: uuid::Uuid) {
        self.inner.close_conversation(id);
    }

    async fn forget(&self, request: &AiRequest) {
        self.inner.forget(request).await
    }
}
