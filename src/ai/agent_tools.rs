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

//! A stage-scoped MCP endpoint for agents that own their tool
//! loop. Only the stage owner can actually run a tool. In daemon mode that
//! is the worker, not the process hosting the AI provider.

use std::{
    convert::Infallible,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use agent_client_protocol::v1::schema::{HttpHeader, McpServerHttp};
use anyhow::{Result, bail};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{AUTHORIZATION, ORIGIN},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use rmcp::{
    ErrorData, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tracing::warn;
use uuid::Uuid;

use super::{AiMessage, AiResponse, AiRole, AiTool, ToolCall, session::LlmSession};

// Separate from AiRequest: local credentials do not belong in transcripts,
// cache keys, debug output, or provider requests to a model.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Endpoint {
    port: u16,
    secret: Uuid,
    #[serde(default = "Uuid::new_v4")]
    id: Uuid,
}

tokio::task_local! {
    pub(crate) static ENDPOINT: Endpoint;
}

impl Endpoint {
    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self {
            port: 1234,
            secret: Uuid::new_v4(),
            id: Uuid::new_v4(),
        }
    }

    #[cfg(feature = "server")]
    pub(crate) fn is_valid(&self) -> bool {
        self.port != 0 && !self.secret.is_nil()
    }

    fn authorization(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    pub(super) fn server(&self) -> McpServerHttp {
        // Keep parallel sessions and the user's own MCP servers separate.
        let name = format!("sashiko_{}", self.id.simple());
        McpServerHttp::new(name, format!("http://127.0.0.1:{}/mcp", self.port))
            .headers(vec![HttpHeader::new("Authorization", self.authorization())])
    }
}

struct Invocation {
    epoch: Uuid,
    call: ToolCall,
    reply: oneshot::Sender<Value>,
}

struct Bridge {
    tools: Vec<Tool>,
    calls: mpsc::Sender<Invocation>,
    active: Arc<Mutex<Option<Uuid>>>,
}

const MAX_CONNECTIONS: usize = 32;
const FRAMING_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_BODY_BYTES: usize = 1024 * 1024;
type McpService = StreamableHttpService<Arc<Bridge>, NeverSessionManager>;

/// The endpoint and its public tool namespace belong to a stage, not a turn.
pub(super) struct Stage {
    endpoint: Endpoint,
    active: Arc<Mutex<Option<Uuid>>>,
    calls: mpsc::Receiver<Invocation>,
    server: tokio::task::JoinHandle<anyhow::Error>,
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Active(Arc<Mutex<Option<Uuid>>>);
impl Drop for Active {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Stage {
    pub async fn new(conversation_id: Uuid, tools: Vec<AiTool>) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let endpoint = Endpoint {
            port: listener.local_addr()?.port(),
            secret: Uuid::new_v4(),
            id: conversation_id,
        };
        let tools = tools
            .into_iter()
            .map(|tool| {
                let Value::Object(schema) = tool.parameters else {
                    bail!("agent tool {} has a non-object input schema", tool.name);
                };
                Ok(Tool::new(tool.name, tool.description, schema))
            })
            .collect::<Result<Vec<_>>>()?;
        let (calls, rx) = mpsc::channel(1);
        let active = Arc::new(Mutex::new(None));
        let bridge = Arc::new(Bridge {
            tools,
            calls,
            active: active.clone(),
        });
        let factory = bridge.clone();
        let service = StreamableHttpService::new(
            move || Ok(factory.clone()),
            Arc::new(NeverSessionManager::default()),
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_max_request_body_bytes(MAX_BODY_BYTES)
                .enforce_origin_validation(),
        );

        let server = tokio::spawn(serve(listener, endpoint.clone(), service));
        Ok(Self {
            endpoint,
            active,
            calls: rx,
            server,
        })
    }

    pub async fn generate(
        &mut self,
        conversation_id: Uuid,
        session: &mut impl LlmSession,
        remaining: &mut usize,
        history: &mut Vec<AiMessage>,
        report_usage: bool,
        generate: impl Future<Output = Result<AiResponse>>,
    ) -> Result<AiResponse> {
        let epoch = Uuid::new_v4();
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = Some(epoch);
        let _active = Active(self.active.clone());
        let mut usage = Vec::new();
        let result = tokio::select! {
            result = ENDPOINT.scope(self.endpoint.clone(), generate) => result,
            err = &mut self.server => Err(err?),
            err = run_tools(conversation_id, epoch, session, &mut self.calls, remaining, history,
                report_usage.then_some(&mut usage)) => Err(err),
        };
        if !usage.is_empty() {
            let mut event = json!({"type": "agent_tool_usages"});
            event["payload"] = Value::Array(usage);
            super::ipc_writer().write_line(&event.to_string()).await?;
        }
        result
    }
}

#[cfg(test)]
pub(super) async fn generate(
    conversation_id: Uuid,
    session: &mut impl LlmSession,
    tools: Vec<AiTool>,
    remaining: &mut usize,
    history: &mut Vec<AiMessage>,
    report_usage: bool,
    generate: impl Future<Output = Result<AiResponse>>,
) -> Result<AiResponse> {
    Stage::new(conversation_id, tools)
        .await?
        .generate(
            conversation_id,
            session,
            remaining,
            history,
            report_usage,
            generate,
        )
        .await
}

async fn run_tools(
    conversation_id: Uuid,
    epoch: Uuid,
    session: &mut impl LlmSession,
    rx: &mut mpsc::Receiver<Invocation>,
    remaining: &mut usize,
    history: &mut Vec<AiMessage>,
    mut usage: Option<&mut Vec<Value>>,
) -> anyhow::Error {
    while let Some(Invocation {
        epoch: started_in,
        call,
        reply,
    }) = rx.recv().await
    {
        if started_in != epoch {
            let _ = reply.send(json!({"error":"The originating turn ended"}));
            continue;
        }
        if reply.is_closed() {
            continue;
        }
        if *remaining == 0 {
            let _ =
                reply.send(json!({"error":"Tool budget exhausted. Return the final answer now."}));
            continue;
        }
        let started = std::time::Instant::now();
        tracing::trace!(target: "sashiko::ai::acp_events", %conversation_id, tool = %call.function_name,
            remaining = *remaining, "acp_event tool start");
        let result = session.call_tools(vec![call.clone()]).await;
        tracing::trace!(target: "sashiko::ai::acp_events", %conversation_id, tool = %call.function_name,
            elapsed_ms = started.elapsed().as_millis(), dispatched = result.is_ok(), "acp_event tool dispatch");
        let result = match result {
            Ok(results) => results,
            Err(e) => return e,
        };
        let Some((id, value)) = result.into_iter().find(|(id, _)| *id == call.id) else {
            return anyhow::anyhow!("missing result for agent tool {}", call.function_name);
        };
        // A cancelled dispatch has neither a result nor a history entry.
        *remaining -= 1;
        history.push(AiMessage {
            role: AiRole::Assistant,
            content: None,
            tool_calls: Some(vec![call.clone()]),
            thought: None,
            thought_signature: None,
            tool_call_id: None,
        });
        history.push(AiMessage {
            role: AiRole::Tool,
            content: Some(tool_text(&value)),
            tool_call_id: Some(id),
            thought: None,
            thought_signature: None,
            tool_calls: None,
        });
        if let Some(usage) = usage.as_deref_mut() {
            usage.push(json!({
                "name": call.function_name,
                "arguments": call.arguments,
                "output_length": tool_text(&value).len(),
            }));
        }
        let _ = reply.send(value);
    }
    anyhow::anyhow!("agent tool bridge closed")
}

fn tool_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("sashiko", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let epoch = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ok_or_else(|| ErrorData::invalid_request("No active stage turn", None))?;
        if !self.tools.iter().any(|tool| tool.name == request.name) {
            return Err(ErrorData::invalid_params(
                "Unknown tool for this stage",
                None,
            ));
        }
        let call = ToolCall {
            id: Uuid::new_v4().to_string(),
            function_name: request.name.into_owned(),
            arguments: Value::Object(request.arguments.unwrap_or_default()),
            thought_signature: None,
        };
        let (reply, rx) = oneshot::channel();
        self.calls
            .send(Invocation { epoch, call, reply })
            .await
            .map_err(|_| ErrorData::internal_error("Stage ended", None))?;
        let value = rx
            .await
            .map_err(|_| ErrorData::internal_error("Stage ended", None))?;
        let content = vec![ContentBlock::text(tool_text(&value))];
        Ok(if value.get("error").is_some() {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        }
        .into())
    }
}

fn status(code: StatusCode) -> Response<http_body_util::combinators::BoxBody<Bytes, Infallible>> {
    let mut response = Response::new(Full::new(Bytes::new()).boxed());
    *response.status_mut() = code;
    response
}

async fn serve(listener: TcpListener, endpoint: Endpoint, service: McpService) -> anyhow::Error {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        warn!(%error, "agent MCP accept failed; retrying");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let service = service.clone();
                let endpoint = endpoint.clone();
                connections.spawn(async move {
                    let handler = service_fn(move |request: Request<Incoming>| {
                        let service = service.clone();
                        let endpoint = endpoint.clone();
                        async move {
                            let headers = request.headers().get_all(AUTHORIZATION);
                            let mut values = headers.iter();
                            let authorized = values.next().is_some_and(|value| {
                                values.next().is_none()
                                    && bool::from(value.as_bytes().ct_eq(endpoint.authorization().as_bytes()))
                            });
                            if request.uri().path() != "/mcp" {
                                return Ok::<_, Infallible>(status(StatusCode::NOT_FOUND));
                            }
                            if request.headers().contains_key(ORIGIN) || !authorized {
                                return Ok(status(StatusCode::FORBIDDEN));
                            }
                            let mut request = request;
                            request.headers_mut().remove(AUTHORIZATION);
                            let (parts, body) = request.into_parts();
                            let body = http_body_util::Limited::new(body, MAX_BODY_BYTES);
                            let bytes = match tokio::time::timeout(FRAMING_TIMEOUT, body.collect()).await {
                                Ok(Ok(data)) => data.to_bytes(),
                                Ok(Err(_)) => return Ok(status(StatusCode::PAYLOAD_TOO_LARGE)),
                                Err(_) => return Ok(status(StatusCode::REQUEST_TIMEOUT)),
                            };
                            Ok(service.handle(Request::from_parts(parts, Full::new(bytes))).await)
                        }
                    });
                    // Limit HTTP framing, not the stage's tool execution time.
                    let connection = http1::Builder::new().keep_alive(false)
                        .timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(FRAMING_TIMEOUT)
                        .serve_connection(TokioIo::new(stream), handler);
                    let _ = connection.await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AiResponseFormat, session::ValidationError};
    use super::*;
    use async_trait::async_trait;
    use rmcp::{
        ServiceExt,
        model::{CallToolRequestParams, ClientConfig},
        transport::{
            StreamableHttpClientTransport,
            streamable_http_client::StreamableHttpClientTransportConfig,
        },
    };

    #[derive(Default)]
    struct Stage {
        calls: usize,
        wait: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl LlmSession for Stage {
        type Output = String;

        fn system_prompt(&self) -> String {
            "system".into()
        }

        fn initial_user_prompt(&self) -> String {
            "task".into()
        }

        fn tools(&self) -> Option<Vec<AiTool>> {
            Some(vec![AiTool {
                name: "lookup".into(),
                description: "Read an item".into(),
                parameters: json!({"type":"object"}),
            }])
        }

        fn response_format(&self) -> Option<AiResponseFormat> {
            None
        }

        async fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
            assert_eq!(name, "lookup");
            assert_eq!(args, json!({"id":1}));
            self.calls += 1;
            if let Some(wait) = &self.wait {
                wait.notified().await;
            }
            // A valid tool can take longer than the HTTP framing deadline.
            tokio::time::pause();
            tokio::time::advance(FRAMING_TIMEOUT + Duration::from_secs(1)).await;
            tokio::time::resume();
            Ok(json!("fixture value"))
        }

        fn validate(&mut self, response: &AiResponse) -> Result<String, ValidationError> {
            if response.content.as_deref() == Some("invalid") {
                return Err(ValidationError::FormatViolation("invalid".into()));
            }
            Ok(response.content.clone().unwrap_or_default())
        }
    }

    struct Agent {
        turns: std::sync::atomic::AtomicUsize,
        fail: bool,
        endpoint: Mutex<Option<Endpoint>>,
    }

    #[tokio::test]
    async fn stale_calls_do_not_spend_the_next_turn_budget() -> Result<()> {
        let epoch = Uuid::new_v4();
        let (tx, mut rx) = mpsc::channel(1);
        let mut stage = Stage::default();
        let mut budget = 1;
        let mut history = Vec::new();
        let agent = async {
            for (started_in, stale) in [(Uuid::new_v4(), true), (epoch, false)] {
                let (reply, result) = oneshot::channel();
                tx.send(Invocation {
                    epoch: started_in,
                    call: ToolCall {
                        id: Uuid::new_v4().to_string(),
                        function_name: "lookup".into(),
                        arguments: json!({"id":1}),
                        thought_signature: None,
                    },
                    reply,
                })
                .await?;
                let result = result.await?;
                if stale {
                    assert_eq!(result["error"], "The originating turn ended");
                } else {
                    assert_eq!(result, json!("fixture value"));
                }
            }
            drop(tx);
            Ok::<_, anyhow::Error>(())
        };
        let tools = run_tools(
            Uuid::new_v4(),
            epoch,
            &mut stage,
            &mut rx,
            &mut budget,
            &mut history,
            None,
        );
        let (agent, _) = tokio::join!(agent, tools);
        agent?;
        assert_eq!(stage.calls, 1);
        assert_eq!(budget, 0);
        assert_eq!(history.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_calls_preserve_the_budget_and_history() -> Result<()> {
        let epoch = Uuid::new_v4();
        let conversation = Uuid::new_v4();
        let (tx, mut rx) = mpsc::channel(1);
        let wait = Arc::new(tokio::sync::Notify::new());
        let mut stage = Stage {
            wait: Some(wait.clone()),
            ..Default::default()
        };
        let mut budget = 1;
        let mut history = Vec::new();
        let call = || ToolCall {
            id: Uuid::new_v4().to_string(),
            function_name: "lookup".into(),
            arguments: json!({"id":1}),
            thought_signature: None,
        };
        let (reply, response) = oneshot::channel();
        tx.send(Invocation {
            epoch,
            call: call(),
            reply,
        })
        .await?;
        let mut tools = Box::pin(run_tools(
            conversation,
            epoch,
            &mut stage,
            &mut rx,
            &mut budget,
            &mut history,
            None,
        ));
        assert!(futures_util::poll!(&mut tools).is_pending());
        drop(tools);
        assert_eq!(stage.calls, 1);
        assert!(response.await.is_err());
        assert_eq!(budget, 1);
        assert!(history.is_empty());

        let (reply, response) = oneshot::channel();
        tx.send(Invocation {
            epoch,
            call: call(),
            reply,
        })
        .await?;
        drop(tx);
        wait.notify_one();
        let _closed = run_tools(
            conversation,
            epoch,
            &mut stage,
            &mut rx,
            &mut budget,
            &mut history,
            None,
        )
        .await;
        assert_eq!(response.await?, json!("fixture value"));
        assert_eq!(stage.calls, 2);
        assert_eq!(budget, 0);
        assert_eq!(history.len(), 2);
        Ok(())
    }

    #[async_trait]
    impl crate::ai::AiProvider for Agent {
        fn uses_agent_tools(&self) -> bool {
            true
        }

        fn get_capabilities(&self) -> crate::ai::ProviderCapabilities {
            crate::ai::ProviderCapabilities {
                model_name: "agent".into(),
                context_window_size: 10000,
            }
        }

        async fn generate_content(&self, request: crate::ai::AiRequest) -> Result<AiResponse> {
            let current = ENDPOINT.with(Clone::clone);
            {
                let mut prior = self.endpoint.lock().unwrap();
                if let Some(prior) = prior.as_ref() {
                    assert!(prior == &current);
                    assert_eq!(prior.server().name, current.server().name);
                } else {
                    *prior = Some(current);
                }
            }
            let turn = self
                .turns
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if turn == 0 {
                let endpoint = ENDPOINT.with(Clone::clone);
                let url = format!("http://127.0.0.1:{}/mcp", endpoint.port);
                let mut headers = std::collections::HashMap::new();
                headers.insert(AUTHORIZATION, endpoint.authorization().parse()?);
                let transport = StreamableHttpClientTransport::from_config(
                    StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers),
                );
                let client = ClientConfig::default().serve(transport).await?;
                assert_eq!(request.tools.unwrap()[0].name, "lookup");
                let args = serde_json::from_value(json!({"id":1}))?;
                client
                    .call_tool(CallToolRequestParams::new("lookup").with_arguments(args))
                    .await?;
                return Err(crate::ai::gemini::GeminiError::TransientError(
                    Duration::ZERO,
                    "retry".into(),
                )
                .into());
            }
            assert!(request.tools.is_none());
            assert!(ENDPOINT.try_with(|_| ()).is_ok());
            assert!(
                request
                    .messages
                    .iter()
                    .any(|m| m.content.as_deref() == Some("fixture value"))
            );
            Ok(AiResponse {
                content: Some(
                    if turn == 1 || self.fail {
                        "invalid"
                    } else {
                        "done"
                    }
                    .into(),
                ),
                thought: None,
                thought_signature: None,
                tool_calls: None,
                usage: None,
                truncated: false,
            })
        }
    }

    #[tokio::test]
    async fn session_keeps_history_and_budget_across_retries() {
        use crate::ai::session::{SessionFailure, SessionRunner};
        for fail in [false, true] {
            let agent = Agent {
                turns: Default::default(),
                fail,
                endpoint: Default::default(),
            };
            let mut stage = Stage::default();
            let result = SessionRunner::new(&agent)
                .with_max_turns(2)
                .with_max_validation_attempts(2)
                .run(&mut stage)
                .await;
            let history = match result {
                Ok(result) => {
                    assert!(!fail);
                    assert_eq!(result.output, "done");
                    result.history
                }
                Err(error) => {
                    assert!(fail, "{error:#}");
                    error.downcast::<SessionFailure>().unwrap().history
                }
            };
            assert_eq!(stage.calls, 1);
            assert_eq!(
                history
                    .iter()
                    .filter(|m| m.content.as_deref() == Some("fixture value"))
                    .count(),
                1
            );
            assert_eq!(history.iter().filter(|m| m.tool_calls.is_some()).count(), 1);
        }
    }

    #[tokio::test]
    async fn sdk_client_calls_only_current_stage_tools_with_bounded_auth() -> Result<()> {
        // The IPC writer owns process stdout. Capture the actual flushed
        // frame in a subprocess rather than replacing the global writer.
        const CHILD: &str = "SASHIKO_TEST_USAGE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "sdk_client_calls_only_current_stage_tools_with_bounded_auth",
                    "--nocapture",
                    "--test-threads=2",
                ])
                .env(CHILD, "1")
                .output()
                .await?;
            assert!(output.status.success(), "{output:?}");
            let events: Vec<Value> = std::str::from_utf8(&output.stdout)?
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            assert_eq!(
                events,
                [json!({"type":"agent_tool_usages","payload":[{
                    "name":"lookup","arguments":{"id":1},"output_length":13
                },{
                    "name":"lookup","arguments":{"id":1},"output_length":13
                }]})]
            );
            return Ok(());
        }
        let mut stage = Stage::default();
        let mut remaining = 2;
        let mut history = Vec::new();
        let tools = stage.tools().unwrap();
        let response = generate(
            Uuid::new_v4(),
            &mut stage,
            tools,
            &mut remaining,
            &mut history,
            true,
            async {
                let endpoint = ENDPOINT.with(Clone::clone);
                let url = format!("http://127.0.0.1:{}/mcp", endpoint.port);
                let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
                let raw = reqwest::Client::new();
                let wrong = raw
                    .post(url.replace("/mcp", "/other"))
                    .header(AUTHORIZATION, endpoint.authorization())
                    .json(&body)
                    .send()
                    .await?;
                assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
                let unauthorized = raw.post(&url).json(&body).send().await?;
                assert_eq!(unauthorized.status(), StatusCode::FORBIDDEN);
                let browser = raw
                    .post(&url)
                    .header(ORIGIN, "null")
                    .header(AUTHORIZATION, endpoint.authorization())
                    .json(&body)
                    .send()
                    .await?;
                assert_eq!(browser.status(), StatusCode::FORBIDDEN);
                let duplicate = raw
                    .post(&url)
                    .header(AUTHORIZATION, endpoint.authorization())
                    .header(AUTHORIZATION, endpoint.authorization())
                    .json(&body)
                    .send()
                    .await?;
                assert_eq!(duplicate.status(), StatusCode::FORBIDDEN);

                let mut headers = std::collections::HashMap::new();
                headers.insert(AUTHORIZATION, endpoint.authorization().parse()?);
                let transport = StreamableHttpClientTransport::from_config(
                    StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers),
                );
                let client = ClientConfig::default().serve(transport).await?;
                let listed = client.list_tools(Default::default()).await?;
                assert!(
                    client
                        .call_tool(CallToolRequestParams::new("undeclared"))
                        .await
                        .is_err()
                );
                assert_eq!(listed.tools.len(), 1);
                assert_eq!(listed.tools[0].name, "lookup");
                let args: serde_json::Map<String, Value> = serde_json::from_value(json!({"id":1}))?;
                let result = client
                    .call_tool(CallToolRequestParams::new("lookup").with_arguments(args.clone()))
                    .await?;
                assert_eq!(
                    serde_json::to_value(&result)?["content"][0]["text"],
                    "fixture value"
                );
                assert_ne!(result.is_error, Some(true));
                let second = client
                    .call_tool(CallToolRequestParams::new("lookup").with_arguments(args.clone()))
                    .await?;
                assert_ne!(second.is_error, Some(true));
                let exhausted = client
                    .call_tool(CallToolRequestParams::new("lookup").with_arguments(args))
                    .await?;
                assert_eq!(exhausted.is_error, Some(true));
                Ok(AiResponse {
                    content: Some("done".into()),
                    thought: None,
                    thought_signature: None,
                    tool_calls: None,
                    usage: None,
                    truncated: false,
                })
            },
        )
        .await?;
        assert_eq!(response.content.as_deref(), Some("done"));
        assert_eq!(stage.calls, 2);
        assert_eq!(remaining, 0);
        assert_eq!(history.len(), 4);
        Ok(())
    }
}
