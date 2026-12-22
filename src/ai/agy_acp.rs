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

//! Antigravity's native ACP agent. Unlike agy-cli, it calls the stage
//! tools itself, so only the final answer is interpreted as model output.

use std::time::Duration;

use agent_client_protocol::v1::schema::{RequestPermissionRequest, ToolKind};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;

use super::{
    AiProvider, AiRequest, AiResponse, AiTool, ProviderCapabilities, acp,
    agent_tools::ENDPOINT,
    cache_identity_with,
    cli_common::{render_system, render_turns},
};
use crate::settings::AiSettings;

const QUOTA_EXHAUSTED: &str =
    "Quota pool exhausted. Contact your administrator to enable overages.";

mod sessions;

pub struct AgyAcpProvider {
    config: Config,
    sessions: sessions::Sessions,
}

#[derive(Clone)]
struct Config {
    model: String,
    binary: String,
    effort: Option<String>,
    context_window_size: usize,
    timeout: Duration,
}

// Antigravity asks via ACP even for a server supplied in session/new.
// Match its structured MCP input, never the human-facing title. Refuse
// native operations and unknown request shapes.
fn stage_tool(
    req: &RequestPermissionRequest,
    server: &str,
    tools: &[AiTool],
) -> Result<(), &'static str> {
    let fields = &req.tool_call.fields;
    if fields.kind != Some(ToolKind::Execute) {
        return Err("not an execute operation");
    }
    let input = fields
        .raw_input
        .as_ref()
        .and_then(|v| v.as_object())
        .ok_or("missing structured input")?;
    if input.len() != 3 {
        return Err("unexpected MCP input shape");
    }
    if input.get("ServerName").and_then(|s| s.as_str()) != Some(server) {
        return Err("MCP server mismatch");
    }
    if !input.get("Arguments").is_some_and(|a| a.is_object()) {
        return Err("invalid MCP arguments");
    }
    let name = input
        .get("ToolName")
        .and_then(|t| t.as_str())
        .ok_or("missing tool name")?;
    if !tools.iter().any(|tool| tool.name == name) {
        return Err("undeclared tool");
    }
    Ok(())
}

impl AgyAcpProvider {
    pub(super) fn new(ai: &AiSettings) -> Result<Self> {
        let cfg = ai.agy_acp.as_ref();
        ensure!(
            !ai.model.trim().is_empty(),
            "agy-acp requires a model ID or name"
        );
        ensure!(
            ai.api_timeout_secs > 0,
            "agy-acp requires a positive api_timeout_secs"
        );
        Ok(Self {
            config: Config {
                model: ai.model.trim().to_owned(),
                binary: cfg.map_or_else(|| "agy".into(), |c| c.binary.clone()),
                effort: cfg
                    .and_then(|c| c.effort.as_deref())
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(str::to_owned),
                context_window_size: cfg.map_or(150_000, |c| c.context_window_size),
                timeout: Duration::from_secs(ai.api_timeout_secs),
            },
            sessions: Default::default(),
        })
    }
}

impl Config {
    async fn run(
        &self,
        request: AiRequest,
        continuation: Option<acp::Continuation>,
    ) -> Result<Option<AiResponse>> {
        acp::ensure_running()?;
        let persistent = continuation.is_some();
        let deadline = tokio::time::Instant::now()
            .checked_add(self.timeout)
            .context("invalid ACP timeout")?;
        let mut prompt = render_system(request.system.as_deref().unwrap_or_default());
        prompt.push_str("\n\n");
        prompt.push_str(&render_turns(&request.messages));
        let server = if let Some(tools) = request.tools.as_ref().filter(|t| !t.is_empty()) {
            let names = tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>();
            let endpoint = ENDPOINT
                .try_with(|e| e.server())
                .context("missing session tool bridge")?;
            prompt.push_str(&format!(
                "\nUse only these tools on the {} MCP server: {}. \
                Call them directly, not as text. The repository is behind those tools, \
                not in this workspace.\n",
                endpoint.name,
                names.join(", ")
            ));
            Some(endpoint)
        } else {
            prompt.push_str("\nDo not use tools.\n");
            None
        };
        if let Some(format) = request
            .response_format
            .as_ref()
            .and_then(|f| f.format_json_schema_instruction())
        {
            prompt.push_str(&format);
        }

        let mut selections = vec![("model", self.model.as_str())];
        if let Some(effort) = self
            .effort
            .as_deref()
            .or_else(|| request.reasoning_effort.map(|e| e.as_agy_effort()))
        {
            selections.push(("thought_level", effort));
        }

        let (workspace, path) = tokio::time::timeout_at(deadline, acp::Workspace::create())
            .await
            .map_err(|_| acp::AcpError::transient("ACP workspace setup timed out"))??;
        let agent = acp::AcpProcess {
            label: "agy-acp".into(),
            binary: self.binary.clone(),
            args: vec![
                "acp".into(),
                "--sandbox".into(),
                "--include-default-customizations=false".into(),
                "--disable-telemetry".into(),
                "--log-file".into(),
                path.join("agy.log").to_string_lossy().into_owned(),
            ],
            working_dir: Some(path),
            env: Default::default(),
        };
        let name = server.as_ref().map(|s| s.name.clone());
        let allow = |req: &RequestPermissionRequest| {
            stage_tool(
                req,
                name.as_deref().ok_or("no MCP server")?,
                request.tools.as_deref().unwrap_or_default(),
            )
        };
        tracing::trace!(target: "sashiko::ai::acp_events", conversation = ?request.conversation_id,
            ?selections, tools = request.tools.as_ref().map_or(0, Vec::len),
            instructions_bytes = prompt.len(), "acp_event configuration");
        let reply = agent
            .run_configured(
                "Follow the task and output contract in your session instructions.",
                acp::Options {
                    workspace: Some(workspace),
                    instructions: Some(&prompt),
                    // Replaying an expired tool session repeats the work from scratch.
                    deadline: Some((
                        deadline,
                        acp::AcpError::fatal("agy-acp request timed out (api_timeout_secs)"),
                    )),
                    conversation: request.conversation_id,
                    selections,
                    server,
                    allow_once: Some(&allow),
                    continuation,
                    #[cfg(test)]
                    usage_observer: None,
                },
            )
            .await?;
        if persistent {
            return Ok(None);
        }
        check_reply(reply).map(Some)
    }
}

fn check_reply(reply: acp::AcpPrompt) -> Result<AiResponse> {
    // agy can report quota exhaustion as a successful end_turn.
    // Match the whole notification, not text quoted in a review.
    let text = reply.text.trim();
    let notice = text.strip_prefix('⚠').map_or(text, |rest| {
        rest.trim_start_matches('\u{fe0f}').trim_start()
    });
    if notice == QUOTA_EXHAUSTED {
        return Err(super::backoff_provider::QuotaPoolExhausted(QUOTA_EXHAUSTED).into());
    }
    if !reply.truncated && text.is_empty() {
        return Err(acp::AcpError::transient("empty agy-acp reply").into());
    }
    Ok(reply.into_native_response())
}

#[async_trait]
impl AiProvider for AgyAcpProvider {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        if request.conversation_id.is_some() {
            self.sessions.generate(&self.config, request).await
        } else {
            self.config
                .run(request, None)
                .await?
                .context("ACP request returned no answer")
        }
    }

    async fn checkpoint_conversation(
        &self,
        checkpoint: super::conversation::Checkpoint,
    ) -> Result<()> {
        self.sessions.checkpoint(checkpoint).await
    }

    fn close_conversation(&self, id: uuid::Uuid) {
        self.sessions.close(id);
    }

    fn uses_agent_tools(&self) -> bool {
        true
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: self.config.model.clone(),
            context_window_size: self.config.context_window_size,
        }
    }

    fn cache_identity(&self) -> String {
        cache_identity_with(
            &self.config.model,
            &[
                ("provider", Some("agy-acp")),
                ("instructions", Some("session-append")),
                ("binary", Some(self.config.binary.as_str())),
                ("effort", self.config.effort.as_deref()),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::AiTool;
    use serde_json::{Value, json};

    #[cfg(unix)]
    #[tokio::test]
    async fn configured_provider_classifies_replies_and_cleans_up() -> Result<()> {
        use crate::ai::{AiErrorClass, classify_ai_error};
        let tmp = tempfile::tempdir()?;
        let binary = tmp.path().join("agent");
        let mut ai: AiSettings = serde_json::from_value(json!({
            "provider":"agy-acp","model":" model ","api_timeout_secs":5,
            "agy_acp":{"binary":binary}
        }))?;
        let mut provider = AgyAcpProvider::new(&ai)?;
        let shared = std::sync::Arc::new(AgyAcpProvider::new(&ai)?);
        assert_eq!(provider.get_capabilities().model_name, "model");
        ai.agy_acp.as_mut().unwrap().effort = Some("high".into());
        assert_ne!(
            provider.cache_identity(),
            AgyAcpProvider::new(&ai)?.cache_identity()
        );
        ai.api_timeout_secs = 0;
        assert!(AgyAcpProvider::new(&ai).is_err());
        ai.api_timeout_secs = 1;
        ai.model.clear();
        assert!(AgyAcpProvider::new(&ai).is_err());
        acp::fake_agent(&binary, &[json!({"result":{"protocolVersion":1}})]);
        let error = provider
            .generate_content(AiRequest::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not advertise"));
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
        let frames = std::fs::read_to_string(binary.with_extension("requests"))?;
        assert_eq!(
            frames.lines().count(),
            1,
            "unsupported agent started a session"
        );
        for text in [
            "done",
            "",
            "⚠ Quota pool exhausted. Contact your administrator to enable overages.",
            "⚠\u{fe0f} Quota pool exhausted. Contact your administrator to enable overages.",
            r#"{"comment":"Quota pool exhausted. Contact your administrator to enable overages."}"#,
        ] {
            acp::fake_agent(
                &binary,
                &[
                    json!({"result":{"protocolVersion":1,"agentCapabilities":{"_meta":{"antigravity":{"systemPrompt":{"append":true}}}}}}),
                    json!({"result":{"sessionId":"active","configOptions":[{"type":"select","id":"model","name":"Model",
                    "currentValue":"model","options":[{"value":"model","name":"Model"}]}]}}),
                    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"active","update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}}),
                    json!({"result":{"stopReason":"end_turn"}}),
                ],
            );
            if text.starts_with('⚠') {
                let quota = std::sync::Arc::new(crate::ai::quota::QuotaManager::new());
                let wrapped = crate::ai::backoff_provider::BackoffProvider::new(
                    shared.clone(),
                    quota.clone(),
                    None,
                );
                let result = tokio::time::timeout(
                    Duration::from_secs(10),
                    wrapped.generate_content(AiRequest::default()),
                )
                .await?;
                let err = result.unwrap_err();
                assert_eq!(classify_ai_error(&err), AiErrorClass::Fatal);
                assert_eq!(err.to_string(), QUOTA_EXHAUSTED);
                assert!(quota.is_in_cooldown().await);
                continue;
            }
            let result = provider.generate_content(AiRequest::default()).await;
            if text.is_empty() {
                let err = result.unwrap_err();
                assert!(err.to_string().contains("empty agy-acp reply"));
                assert!(matches!(
                    classify_ai_error(&err),
                    AiErrorClass::Transient { .. }
                ));
            } else {
                assert_eq!(result?.content.as_deref(), Some(text));
            }
        }
        crate::test_support::write_executable_script(
            &binary,
            "#!/bin/sh\npwd > \"$0.cwd\"\nwhile read -r line; do :; done\n",
        );
        // Advance the deadline only after the child has published its
        // workspace. The shell can create the file before pwd writes it.
        let marker = binary.with_extension("cwd");
        provider.config.timeout = Duration::from_secs(30);
        for persistent in [false, true] {
            for cancel in [true, false] {
                let id = persistent.then(uuid::Uuid::new_v4);
                let mut pending = Box::pin(provider.generate_content(AiRequest {
                    conversation_id: id,
                    ..Default::default()
                }));
                let start = std::time::Instant::now();
                let path = loop {
                    tokio::select! {
                        result = &mut pending => panic!("unexpected reply: {result:?}"),
                        () = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                    if let Ok(cwd) = std::fs::read_to_string(&marker)
                        && cwd.ends_with('\n')
                        && !cwd.trim().is_empty()
                    {
                        break std::path::PathBuf::from(cwd.trim());
                    }
                    assert!(
                        start.elapsed() < Duration::from_secs(10),
                        "agent did not start"
                    );
                };
                assert!(path.is_dir());
                if cancel {
                    drop(pending);
                    while path.exists() {
                        assert!(
                            start.elapsed() < Duration::from_secs(15),
                            "workspace not removed"
                        );
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } else {
                    tokio::time::pause();
                    tokio::time::advance(provider.config.timeout).await;
                    let err = pending.await.unwrap_err();
                    tokio::time::resume();
                    assert!(err.to_string().contains("timed out"));
                    assert_eq!(classify_ai_error(&err), AiErrorClass::Fatal);
                    assert!(!path.exists());
                }
                std::fs::remove_file(&marker)?;
                if let Some(id) = id {
                    provider.close_conversation(id);
                }
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stage_tools_require_bridge_and_honor_effort_override() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for (fixed, expected) in [(None, "low"), (Some("high"), "high")] {
            let binary = tmp.path().join(expected);
            let ai = serde_json::from_value(json!({
                "provider":"agy-acp","model":"model","api_timeout_secs":5,
                "agy_acp":{"binary":binary,"effort":fixed}
            }))?;
            let provider = AgyAcpProvider::new(&ai)?;
            let request = AiRequest {
                tools: Some(vec![AiTool {
                    name: "lookup".into(),
                    description: "Read".into(),
                    parameters: json!({}),
                }]),
                reasoning_effort: Some(crate::ai::ReasoningEffort::Low),
                ..Default::default()
            };
            let error = provider
                .generate_content(request.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("missing session tool bridge"));
            acp::fake_agent(
                &binary,
                &[
                    json!({"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true},"_meta":{"antigravity":{"systemPrompt":{"append":true}}}}}}),
                    json!({"result":{"sessionId":"active","configOptions":[
                        {"type":"select","id":"model","name":"Model","currentValue":"model","options":[{"value":"model","name":"Model"}]},
                        {"type":"select","id":"thought_level","name":"Effort","currentValue":expected,
                            "options":[{"value":expected,"name":expected}]}
                    ]}}),
                    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"active","update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}),
                    json!({"result":{"stopReason":"end_turn"}}),
                ],
            );
            ENDPOINT
                .scope(
                    crate::ai::agent_tools::Endpoint::fixture(),
                    provider.generate_content(request),
                )
                .await?;
            let frames = std::fs::read_to_string(binary.with_extension("requests"))?;
            let setup: Value = serde_json::from_str(frames.lines().nth(1).unwrap())?;
            let server = &setup["params"]["mcpServers"][0];
            assert_eq!(server["url"], "http://127.0.0.1:1234/mcp");
            assert_eq!(server["headers"][0]["name"], "Authorization");
            let instructions = setup["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
                .as_str()
                .unwrap();
            assert!(instructions.contains(server["name"].as_str().unwrap()));
            assert!(instructions.contains("lookup"));
            let prompt = frames.lines().last().unwrap();
            assert!(!prompt.contains("lookup"));
        }
        Ok(())
    }

    #[test]
    fn permissions_require_the_current_server_and_a_declared_mcp_tool() {
        let tools = vec![AiTool {
            name: "lookup".into(),
            description: "Read an item".into(),
            parameters: json!({"type":"object"}),
        }];
        let allowed = |kind: &str, input: Value| {
            let request = serde_json::from_value(json!({
                "sessionId":"s1", "options":[], "toolCall":{
                    "toolCallId":"1", "kind":kind, "title":"MCP Tool lookup", "rawInput":input,
                }
            }))
            .unwrap();
            stage_tool(&request, "current", &tools)
        };
        let mut input = json!({"ServerName":"current","ToolName":"lookup","Arguments":{}});
        assert_eq!(allowed("execute", input.clone()), Ok(()));
        assert_eq!(
            allowed("edit", input.clone()),
            Err("not an execute operation")
        );
        assert_eq!(
            allowed("execute", json!({"command":"lookup"})),
            Err("unexpected MCP input shape")
        );
        input["ServerName"] = json!("other");
        assert_eq!(
            allowed("execute", input.clone()),
            Err("MCP server mismatch")
        );
        input["ServerName"] = json!("current");
        input["ToolName"] = json!("unknown");
        assert_eq!(allowed("execute", input), Err("undeclared tool"));
    }
}
