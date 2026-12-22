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

//! This test executable doubles as an ACP agent. Re-executing it exercises
//! real process/session/workspace ownership without shell scripts or a model.

use std::{path::PathBuf, sync::Mutex, time::Duration};

use agent_client_protocol::{
    Agent, ByteStreams, Client, Responder, V1,
    v1::{
        ConnectionTo,
        schema::{
            ContentBlock, ContentChunk, InitializeRequest, InitializeResponse, NewSessionRequest,
            NewSessionResponse, PromptRequest, PromptResponse, SessionId, SessionNotification,
            SessionUpdate, StopReason, TextContent,
        },
    },
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use sashiko::ai::{
    AiResponse, LlmSession, SessionRunner, ValidationError, create_provider_from_ai,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Evidence {
    pid: u32,
    cwd: PathBuf,
    native: String,
    sessions: usize,
    turn: usize,
    marker: String,
    instructions_bytes: usize,
}

async fn agent() -> Result<()> {
    let state = std::sync::Arc::new(Mutex::new(Evidence::default()));
    let new_state = state.clone();
    Agent
        .v1()
        .on_receive_request(
            async |request: InitializeRequest, responder: Responder<InitializeResponse, V1>, _| {
                responder.respond(
                    InitializeResponse::new(request.protocol_version).agent_capabilities(
                        serde_json::from_value(json!({
                            "_meta":{"antigravity":{"systemPrompt":{"append":true}}}
                        }))
                        .unwrap(),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest,
                        responder: Responder<NewSessionResponse, V1>,
                        _| {
                let mut state = new_state.lock().unwrap();
                state.sessions += 1;
                assert_eq!(state.sessions, 1);
                state.pid = std::process::id();
                state.native = format!("fixture-{}", state.pid);
                state.cwd = request.cwd;
                assert_eq!(state.cwd, std::env::current_dir().unwrap());
                let instructions =
                    request.meta.as_ref().unwrap()["antigravity"]["systemPrompt"]["append"]
                        .as_str()
                        .unwrap();
                assert!(instructions.contains("initial stage instructions"));
                state.instructions_bytes = instructions.len();
                assert!(state.instructions_bytes > 300_000);
                state.marker = instructions
                    .split("ORIGINAL_STAGE:")
                    .nth(1)
                    .and_then(|rest| rest.lines().next())
                    .unwrap()
                    .to_owned();
                assert!(instructions.contains(&format!("END_OF_STAGE_CONTEXT:{}", state.marker)));
                responder.respond(
                    serde_json::from_value(json!({
                        "sessionId": state.native,
                        "configOptions": [{
                            "id":"model", "name":"Model", "type":"select",
                            "currentValue":"fixture",
                            "options":[{"value":"fixture", "name":"Fixture"}]
                        }]
                    }))
                    .unwrap(),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest,
                        responder: Responder<PromptResponse, V1>,
                        connection: ConnectionTo<Client>| {
                let text = request
                    .prompt
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                let evidence = {
                    let mut state = state.lock().unwrap();
                    assert_eq!(request.session_id, SessionId::new(state.native.clone()));
                    state.turn += 1;
                    assert!(!text.contains("ORIGINAL_STAGE:"));
                    assert!(!text.contains("initial stage instructions"));
                    if state.turn == 1 {
                        assert!(text.contains("session instructions"));
                    } else {
                        assert!(text.contains("correct the answer"));
                    }
                    state.clone()
                };
                if text.contains("stall after correction") {
                    tokio::fs::write(evidence.cwd.join("stalled"), b"ready")
                        .await
                        .unwrap();
                    return std::future::pending().await;
                }
                connection.send_notification(SessionNotification::new(
                    request.session_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(serde_json::to_string(&evidence).unwrap()),
                    ))),
                ))?;
                responder.respond(
                    PromptResponse::new(StopReason::EndTurn).usage(
                        serde_json::from_value::<agent_client_protocol::v1::schema::Usage>(json!({
                            "inputTokens":10, "outputTokens":1, "totalTokens":11,
                            "cachedReadTokens":5
                        }))
                        .unwrap(),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(ByteStreams::new(
            tokio::io::stdout().compat_write(),
            tokio::io::stdin().compat(),
        ))
        .await?;
    Ok(())
}

struct Correction {
    marker: String,
    stall: Option<oneshot::Sender<Evidence>>,
}

impl Correction {
    fn new() -> Self {
        Self {
            marker: Uuid::new_v4().to_string(),
            stall: None,
        }
    }
}

#[async_trait]
impl LlmSession for Correction {
    type Output = Evidence;

    fn system_prompt(&self) -> String {
        "initial stage instructions".into()
    }

    fn initial_user_prompt(&self) -> String {
        format!(
            "ORIGINAL_STAGE:{}\n{}\nEND_OF_STAGE_CONTEXT:{}\n",
            self.marker,
            "context Ω🧪\n".repeat(30_000),
            self.marker,
        )
    }

    fn validate(&mut self, response: &AiResponse) -> Result<Evidence, ValidationError> {
        let evidence: Evidence = serde_json::from_str(response.content.as_deref().unwrap())
            .map_err(|error| ValidationError::Fatal(error.to_string()))?;
        assert_eq!(evidence.marker, self.marker);
        assert_eq!(evidence.sessions, 1);
        if evidence.turn == 1 {
            let mut feedback = "correct the answer".to_owned();
            if let Some(stall) = self.stall.take() {
                stall.send(evidence).unwrap();
                feedback.push_str("; stall after correction");
            }
            return Err(ValidationError::FormatViolation(feedback));
        }
        assert_eq!(evidence.turn, 2);
        Ok(evidence)
    }
}

async fn wait_until(mut ready: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("ACP fixture did not reach the expected state")
}

async fn cleaned(evidence: &Evidence) -> Result<()> {
    wait_until(|| !evidence.cwd.exists()).await?;
    #[cfg(target_os = "linux")]
    ensure!(
        !PathBuf::from(format!("/proc/{}", evidence.pid)).exists(),
        "workspace removed before the ACP child was reaped"
    );
    Ok(())
}

async fn check_conversations() -> Result<()> {
    let provider = create_provider_from_ai(&serde_json::from_value(json!({
        "provider":"agy-acp", "model":"fixture", "api_timeout_secs":10,
        "agy_acp":{"binary":std::env::current_exe()?}
    }))?)?;
    let runner = SessionRunner::new(provider.as_ref());
    let mut first = Correction::new();
    let mut second = Correction::new();
    let (first, second) = tokio::try_join!(runner.run(&mut first), runner.run(&mut second))?;
    ensure!(first.output.pid != second.output.pid);
    ensure!(first.output.native != second.output.native);
    ensure!(first.output.cwd != second.output.cwd);
    for result in [first, second] {
        ensure!(result.usage.prompt_tokens == 20);
        ensure!(result.usage.completion_tokens == 2);
        ensure!(result.usage.cached_tokens == Some(10));
        cleaned(&result.output).await?;
    }

    let (send, evidence) = oneshot::channel();
    let mut cancelled = Correction::new();
    cancelled.stall = Some(send);
    let mut run = Box::pin(runner.run(&mut cancelled));
    let evidence = tokio::select! {
        evidence = evidence => evidence?,
        result = &mut run => anyhow::bail!("unexpected early result: {:?}", result.err()),
    };
    tokio::select! {
        ready = wait_until(|| evidence.cwd.join("stalled").exists()) => ready?,
        result = &mut run => anyhow::bail!("unexpected completed stall: {:?}", result.err()),
    }
    drop(run);
    cleaned(&evidence).await?;
    check_worker_output().await?;
    check_shutdown().await?;
    Ok(())
}

async fn check_shutdown() -> Result<()> {
    use sashiko::ai::{AiErrorClass, AiRequest, classify_ai_error};
    let provider = create_provider_from_ai(&serde_json::from_value(json!({
        "provider":"agy-acp", "model":"fixture", "api_timeout_secs":10,
        "agy_acp":{"binary":std::env::current_exe()?}
    }))?)?;
    let session = Correction::new();
    let response = provider
        .generate_content(AiRequest {
            conversation_id: Some(Uuid::new_v4()),
            system: Some(session.system_prompt()),
            messages: vec![serde_json::from_value(json!({
                "role":"user", "content":session.initial_user_prompt()
            }))?],
            ..Default::default()
        })
        .await?;
    let evidence: Evidence =
        serde_json::from_str(response.content.as_deref().context("missing evidence")?)?;
    ensure!(evidence.cwd.exists());

    // Both idle actors and a caller awaiting an active turn must drain.
    let runner = SessionRunner::new(provider.as_ref());
    let (send, first) = oneshot::channel();
    let mut active = Correction::new();
    active.stall = Some(send);
    let mut run = Box::pin(runner.run(&mut active));
    let active = tokio::select! {
        evidence = first => evidence?,
        result = &mut run => anyhow::bail!("unexpected early result: {:?}", result.err()),
    };
    tokio::select! {
        ready = wait_until(|| active.cwd.join("stalled").exists()) => ready?,
        result = &mut run => anyhow::bail!("unexpected completed stall: {:?}", result.err()),
    }
    let (result, ()) = tokio::join!(run, sashiko::ai::acp::shutdown());
    let error = result
        .err()
        .context("shutdown must fail the pending turn")?;
    ensure!(
        matches!(classify_ai_error(&error), AiErrorClass::Fatal),
        "{error:#}"
    );
    ensure!(format!("{error:#}").contains("shutting down"));
    ensure!(
        !evidence.cwd.exists(),
        "shutdown returned before removing the workspace"
    );
    cleaned(&evidence).await?;
    cleaned(&active).await?;
    for conversation_id in [None, Some(Uuid::new_v4())] {
        let error = provider
            .generate_content(AiRequest {
                conversation_id,
                ..Default::default()
            })
            .await
            .err()
            .context("shutdown must reject new admissions")?;
        ensure!(
            matches!(classify_ai_error(&error), AiErrorClass::Fatal),
            "{error:#}"
        );
        ensure!(format!("{error:#}").contains("shutting down"));
    }
    // The shared Kiro/Goose path must reject work before trying to spawn.
    let error = sashiko::ai::acp::AcpProcess {
        label: "shutdown fixture".into(),
        binary: "/nonexistent/closed-acp-provider".into(),
        args: Vec::new(),
        working_dir: None,
        env: Default::default(),
    }
    .run_prompt("closed", None, 10)
    .await
    .err()
    .context("shutdown must reject stateless subprocesses")?;
    ensure!(
        matches!(classify_ai_error(&error), AiErrorClass::Fatal),
        "{error:#}"
    );
    ensure!(format!("{error:#}").contains("shutting down"));
    Ok(())
}

async fn worker_output() -> Result<()> {
    use sashiko::ai::{AiRequest, conversation::Checkpoint};
    let settings =
        |provider| serde_json::from_value(json!({"provider":provider,"model":"fixture"}));
    let checkpoint = Checkpoint::new(
        &AiRequest {
            conversation_id: Some(Uuid::new_v4()),
            ..Default::default()
        },
        &[],
    )?;
    for provider in ["stdio-gemini", "stdio-claude"] {
        let provider = create_provider_from_ai(&settings(provider)?)?;
        provider.close_conversation(checkpoint.id);
        provider.checkpoint_conversation(checkpoint.clone()).await?;
    }
    let provider = create_provider_from_ai(&settings("stdio-agy-acp")?)?;
    let frames = async {
        for _ in 0..32 {
            provider.checkpoint_conversation(checkpoint.clone()).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = json!({"patchset_id":1,"padding":"x".repeat(256 * 1024)});
    tokio::try_join!(frames, sashiko::local_review::print_worker_json(&result))?;
    Ok(())
}

async fn check_worker_output() -> Result<()> {
    let output = tokio::process::Command::new(std::env::current_exe()?)
        .args(["worker-output-fixture", "--sashiko-fixture"])
        .output()
        .await?;
    ensure!(output.status.success(), "worker output fixture failed");
    let rows = String::from_utf8(output.stdout)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(rows.len() == 33, "unexpected non-agent lifecycle output");
    ensure!(
        rows.iter()
            .filter(|row| row["type"] == "ai_conversation")
            .count()
            == 32
    );
    let result = rows
        .iter()
        .find(|row| row["patchset_id"] == 1)
        .context("missing final JSON")?;
    ensure!(result["padding"].as_str().map(str::len) == Some(256 * 1024));
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn main() -> Result<()> {
    match (
        std::env::args().nth(1).as_deref(),
        std::env::args().nth(2).as_deref(),
    ) {
        (Some("acp"), Some("--sandbox")) => runtime()?.block_on(agent()),
        (Some("worker-output-fixture"), Some("--sashiko-fixture")) => {
            runtime()?.block_on(worker_output())
        }
        _ => {
            let args = libtest_mimic::Arguments::from_args();
            let test = libtest_mimic::Trial::test("acp_conversations", || {
                let run = || -> Result<()> {
                    let log = tempfile::NamedTempFile::new()?;
                    let subscriber = tracing_subscriber::fmt()
                        .with_env_filter("sashiko::ai::acp_events=trace")
                        .with_ansi(false)
                        .without_time()
                        .with_writer(log.reopen()?)
                        .finish();
                    runtime()?.block_on(async {
                        let result = tokio::time::timeout(
                            Duration::from_secs(30),
                            check_conversations().with_subscriber(subscriber),
                        )
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r);
                        sashiko::ai::cli_common::kill_live_groups();
                        sashiko::ai::acp::shutdown().await;
                        result
                    })?;
                    let trace = std::fs::read_to_string(log.path())?;
                    ensure!(
                        trace.matches("step=\"session\" detail=\"closed\"").count() == 5,
                        "success, cancelled and shutdown sessions must all close: {trace}"
                    );
                    Ok(())
                };
                run().map_err(|e| format!("{e:#}").into())
            });
            libtest_mimic::run(&args, vec![test]).exit();
        }
    }
}
