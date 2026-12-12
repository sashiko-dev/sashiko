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

use super::*;
use crate::ai::codex_cli::CyberTier;
use crate::ai::{AiErrorClass, AiProvider, classify_ai_error};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::fs;
use tempfile::{TempDir, tempdir};
use tokio::net::{UnixListener, UnixStream};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

#[tokio::test]
async fn discovery_only_starts_a_stopped_daemon_when_allowed() {
    for (auto_start, probe, start, expected, calls) in [
        (true, "running", "", "daemon", "version\n"),
        (false, "running", "", "daemon", "version\n"),
        (true, "notRunning", "started", "daemon", "version\nstart\n"),
        (
            true,
            "notRunning",
            "alreadyRunning",
            "daemon",
            "version\nstart\n",
        ),
        (true, "notRunning", "fail", "error", "version\nstart\n"),
        (false, "notRunning", "", "error", "version\n"),
        (true, "unsupported", "", "error", "version\n"),
        (false, "unsupported", "", "error", "version\n"),
        (true, "unknown", "", "error", "version\n"),
        (true, "fail", "", "error", "version\n"),
    ] {
        let dir = tempdir().unwrap();
        let binary = dir.path().join("codex");
        // Record every invocation and reject extra arguments, especially
        // launch-time overrides that affect other daemon clients.
        let script = format!(
            r#"#!/bin/sh
echo "$3" >> "$0.calls"
[ -z "$(ls -A)" ] || exit 1
[ "$#" = 3 ] && [ "$1" = app-server ] && [ "$2" = daemon ] || exit 1
case "$3" in
    version) state={probe} ;;
    start) state={start} ;;
    *) exit 1 ;;
esac
case "$state" in
    unsupported) exit 2 ;;
    fail) exit 1 ;;
esac
printf '{{"status":"%s","socketPath":"/tmp/managed.sock"}}\n' "$state"
"#
        );
        crate::test_support::write_executable_script(&binary, &script);
        let mut provider = configured(json!({"auto_start":auto_start}));
        provider.connector.binary = binary.clone();
        let (result, other) =
            tokio::join!(provider.connector.resolve(), provider.connector.resolve());
        assert_eq!(result.is_err(), other.is_err());
        let actual = match result {
            Ok(daemon) => {
                assert_eq!(daemon.path, Path::new("/tmp/managed.sock"));
                "daemon"
            }
            Err(err) => {
                if probe == "unsupported" {
                    assert!(err.to_string().contains("daemon support"));
                }
                "error"
            }
        };
        assert_eq!(actual, expected, "{probe} {start} auto_start={auto_start}");
        let recorded = fs::read_to_string(binary.with_extension("calls")).unwrap_or_default();
        assert_eq!(recorded, calls);
    }
}

struct Server {
    _dir: TempDir,
    listener: UnixListener,
}

fn setup() -> (Server, CodexCliProvider) {
    setup_with(json!({"effort":"medium","auto_start":false}))
}

fn setup_with(options: Value) -> (Server, CodexCliProvider) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("codex.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let provider = configured(options);
    *provider.connector.state.try_lock().unwrap() = Discovery::Running(Arc::new(Daemon::new(path)));
    (
        Server {
            _dir: dir,
            listener,
        },
        provider,
    )
}

struct Peer(WebSocketStream<UnixStream>);

impl Server {
    async fn catalog(&self, page: Value) {
        let mut peer = self.connect_program(true).await;
        let request = peer.read("model/list").await;
        assert_eq!(request["params"]["includeHidden"], true);
        assert!(request["params"]["cursor"].is_null());
        peer.reply(&request, page).await;
    }

    async fn connect(&self) -> Peer {
        self.connect_program(false).await
    }

    async fn accept(&self) -> Peer {
        let (stream, _) = self.listener.accept().await.unwrap();
        Peer(accept_async(stream).await.unwrap())
    }

    async fn connect_program(&self, program: bool) -> Peer {
        let mut peer = self.accept().await;
        let init = peer.read("initialize").await;
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], program);
        peer.reply(&init, json!({"userAgent":"test"})).await;
        peer.read("initialized").await;
        peer
    }

    async fn thread(&self, id: &str) -> Peer {
        let mut peer = self.connect().await;
        peer.start(id, |_| {}).await;
        peer
    }
}

impl Peer {
    async fn read(&mut self, method: &str) -> Value {
        if method == "thread/start" {
            let read = self.read_raw("config/read").await;
            assert_eq!(read["params"]["includeLayers"], false);
            self.reply(&read, json!({"config":{}})).await;
        }
        self.read_raw(method).await
    }

    async fn read_raw(&mut self, method: &str) -> Value {
        let frame = self.0.next().await.unwrap().unwrap();
        let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(msg["method"], method);
        msg
    }

    async fn send(&mut self, msg: Value) {
        self.0.send(Message::text(msg.to_string())).await.unwrap();
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({"id":request["id"],"result":result})).await;
    }

    async fn start(&mut self, id: &str, change: impl FnOnce(&mut Value)) -> String {
        self.start_route(id, "test", "medium", change).await
    }

    async fn start_route(
        &mut self,
        id: &str,
        model: &str,
        effort: &str,
        change: impl FnOnce(&mut Value),
    ) -> String {
        let req = self.read("thread/start").await;
        let p = &req["params"];
        let cwd = Path::new(p["cwd"].as_str().unwrap());
        assert!(cwd.is_absolute() && cwd != std::env::current_dir().unwrap());
        assert_eq!(cwd.read_dir().unwrap().count(), 0);
        assert_eq!(p["sandbox"], "read-only");
        assert_eq!(p["approvalPolicy"], "never");
        assert_eq!(p["ephemeral"], true);
        assert_eq!(p["serviceName"], "sashiko");
        assert_eq!(p["model"], model);
        assert_eq!(p["config"]["model_reasoning_effort"], effort);
        assert!(p.get("daybreakEnabled").is_none());
        assert_eq!(p["config"]["project_doc_max_bytes"], 0);
        assert_eq!(p["config"]["features.apps"], false);
        assert_eq!(p["config"]["features.plugins"], false);
        assert_eq!(p["config"]["features.shell_tool"], false);
        assert_eq!(p["config"]["features.goals"], false);
        assert_eq!(p["config"]["tools.update_plan.enabled"], false);
        assert_eq!(
            p["config"]["tools.experimental_request_user_input.enabled"],
            false
        );
        assert_eq!(p["config"]["thread_unload_delay_secs"], 0);
        assert_eq!(p["config"]["skills.include_instructions"], false);
        let role = p["baseInstructions"].as_str().unwrap();
        assert!(!role.contains("original-system"));
        assert!(!role.contains("initial-question"));
        assert_eq!(p["config"]["web_search"], "disabled");
        let mut reply = json!({
            "thread":{"id":id,"ephemeral":true}, "cwd":p["cwd"], "model":model,
            "approvalPolicy":"never", "reasoningEffort":effort,
            "sandbox":{"type":"readOnly","networkAccess":false}
        });
        change(&mut reply);
        self.reply(&req, reply).await;
        role.to_owned()
    }

    async fn ack(&mut self, req: &Value, turn: &str) {
        self.reply(req, json!({"turn":{"id":turn}})).await;
    }

    async fn expect_rejection(&mut self, request: &Value) {
        self.send(json!({
            "id":request["id"], "method":"item/commandExecution/requestApproval", "params":{}
        }))
        .await;
        let reply = self.0.next().await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(reply["id"], request["id"]);
        assert!(reply["error"].is_object());
    }

    async fn event(&mut self, thread: &str, turn: &str, method: &str, mut p: Value) {
        p["threadId"] = json!(thread);
        p["turnId"] = json!(turn);
        self.send(json!({"method":method,"params":p})).await;
    }

    async fn answer(&mut self, thread: &str, turn: &str, text: &str) {
        self.event(
            thread,
            turn,
            "item/completed",
            json!({
                "item":{"type":"agentMessage","text":text,"phase":"final_answer"}
            }),
        )
        .await;
    }

    async fn done(&mut self, thread: &str, turn: &str) {
        self.send(json!({"method":"turn/completed","params":{
            "threadId":thread,"turn":{"id":turn,"status":"completed"}
        }}))
        .await;
    }
}

fn request() -> AiRequest {
    serde_json::from_value(json!({
        "system":"original-system",
        "messages":[{"role":"user","content":"initial-question"}],
        "conversation_id":Uuid::new_v4(),
        "tools":[{"name":"git_show","description":"show","parameters":{}}]
    }))
    .unwrap()
}

async fn tool_call(peer: &mut Peer) {
    let turn = peer.read("turn/start").await;
    assert_eq!(turn["params"]["threadId"], "a");
    let prompt = turn["params"]["input"][0]["text"].as_str().unwrap();
    assert!(prompt.contains("original-system"));
    assert!(prompt.starts_with("<available_tools>"));
    assert_eq!(prompt.matches("git_show").count(), 1);
    assert!(!prompt.contains("RESPONSE FORMAT"));
    peer.answer(
        "a",
        "one",
        r#"{"tool_calls":[{"id":"c1","function_name":"git_show","arguments":{"object":"HEAD"}}]}"#,
    )
    .await;
    peer.ack(&turn, "one").await;
    peer.event(
        "a",
        "one",
        "thread/tokenUsage/updated",
        json!({
            "tokenUsage":{"total":{"inputTokens":100,"outputTokens":10,"cachedInputTokens":80}}
        }),
    )
    .await;
    peer.done("a", "one").await;
}

async fn follow_up(provider: &CodexCliProvider) -> AiRequest {
    let mut req = request();
    let answer = provider.generate_content(req.clone()).await.unwrap();
    assert_eq!(answer.usage.as_ref().unwrap().total_tokens, 110);
    assert_eq!(answer.tool_calls.as_ref().unwrap()[0].id, "c1");
    req.messages.push(answer.to_assistant_message());
    req.messages.push(
        serde_json::from_value(json!({
            "role":"tool","tool_call_id":"c1","content":"tool-response"
        }))
        .unwrap(),
    );
    req
}

#[tokio::test]
async fn discovery_recovers_after_a_failed_probe() {
    let dir = tempdir().unwrap();
    let binary = dir.path().join("codex");
    let mut provider = configured(Value::Null);
    crate::test_support::write_executable_script(
        &binary,
        "#!/bin/sh\necho 'configuration error: token=abc123hidden' >&2\nexit 1\n",
    );
    provider.connector.binary = binary.clone();
    let err = provider
        .connector
        .resolve()
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("configuration error"), "{err}");
    assert!(!err.contains("abc123hidden"), "{err}");
    crate::test_support::write_executable_script(
        &binary,
        r#"#!/bin/sh
echo '{"status":"running","socketPath":"/tmp/new.sock"}'
"#,
    );
    match &mut *provider.connector.state.try_lock().unwrap() {
        Discovery::Failed { until, .. } => *until = Instant::now(),
        _ => panic!("missing discovery cooldown"),
    }
    let daemon = provider.connector.resolve().await.unwrap();
    assert_eq!(daemon.path, Path::new("/tmp/new.sock"));
}

fn capture_log() -> (
    tempfile::NamedTempFile,
    tracing::subscriber::DefaultGuard,
    tracing::Dispatch,
) {
    let log = tempfile::NamedTempFile::new().unwrap();
    // With only one dispatch, tracing can cache the interest of whichever
    // test thread first emits an event. Keep per-dispatch filtering.
    let other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(log.reopen().unwrap())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (log, guard, other)
}

#[tokio::test]
async fn failed_rediscovery_logs_a_setup_error() {
    let (server, mut provider) = setup();
    let dir = server._dir.path();
    *provider.connector.state.try_lock().unwrap() =
        Discovery::Running(Arc::new(Daemon::new(dir.join("gone"))));
    provider.connector.binary = dir.join("missing-codex");
    let (log, _guard, _other) = capture_log();
    provider.generate_content(request()).await.unwrap_err();
    let log = fs::read_to_string(log.path()).unwrap();
    let usage = log
        .lines()
        .find_map(|line| line.split_once("codex_usage "))
        .unwrap()
        .1;
    assert_eq!(
        serde_json::from_str::<Value>(usage).unwrap()["outcome"],
        "setup_error"
    );
}

#[tokio::test]
async fn missing_socket_rechecks_discovery_before_submission() {
    let (server, mut provider) = setup();
    let dir = server._dir.path();
    *provider.connector.state.try_lock().unwrap() =
        Discovery::Running(Arc::new(Daemon::new(dir.join("gone"))));
    provider.connector.binary = dir.join("codex");
    crate::test_support::write_executable_script(
        &provider.connector.binary,
        r#"#!/bin/sh
echo "$3" >> "$0.calls"
printf '{"status":"running","socketPath":"%s.sock"}\n' "$0"
"#,
    );
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.ack(&turn, "one").await;
        peer.answer("a", "one", "recovered").await;
        peer.done("a", "one").await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().content.as_deref(), Some("recovered"));
    assert_eq!(
        fs::read_to_string(dir.join("codex.calls")).unwrap(),
        "version\n"
    );
}

#[tokio::test]
async fn catalog_is_paginated_and_shared_only_within_one_review() {
    let (server, mut first) = setup();
    first.prepared.take();
    let serve = async {
        let mut peer = server.connect_program(true).await;
        let list = peer.read("model/list").await;
        assert_eq!(list["params"]["includeHidden"], true);
        assert!(list["params"]["cursor"].is_null());
        peer.reply(&list, json!({
            "data": [
                {"model":"legacy"},
                {"model":"unknown","availableAccessPrograms":{"cyber":["future"]}},
                {"model":"hidden","availableAccessPrograms":{"cyber":["standard","daybreakBlue"]}}
            ],
            "nextCursor":"opaque:abc=="
        })).await;
        let more = peer.read("model/list").await;
        assert_eq!(more["params"]["includeHidden"], true);
        assert_eq!(more["params"]["cursor"], "opaque:abc==");
        peer.reply(
            &more,
            json!({
                "data":[{"model":"test","availableAccessPrograms":{
                    "cyber":["daybreakRed","standard","daybreakBlue"]
                }}],
                "nextCursor":null
            }),
        )
        .await;
    };
    let client = async {
        tokio::try_join!(first.prepare(), first.prepare()).unwrap();
        first.prepare().await.unwrap();
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
    assert_eq!(
        *first.available_models.lock().unwrap(),
        [
            ("test".to_owned(), CyberTier::DaybreakRed),
            ("hidden".to_owned(), CyberTier::DaybreakBlue)
        ]
    );
    assert_eq!(
        first.routes.lock().unwrap()[0].cyber_tier,
        CyberTier::DaybreakRed
    );

    let (server, mut next) = setup();
    next.prepared.take();
    let page = json!({"data":[{"model":"test","availableAccessPrograms":{"cyber":["standard"]}}]});
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(next.prepare(), server.catalog(page))
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(
        next.routes.lock().unwrap()[0].cyber_tier,
        CyberTier::Standard
    );
    assert_ne!(first.cache_identity(), next.cache_identity());
}

#[tokio::test]
async fn incomplete_catalog_keeps_account_defaults_and_explicit_settings() {
    for invalid in [
        json!({"data":[], "nextCursor":"same"}),
        json!({"data":[], "nextCursor":17}),
        json!({"unexpected":[]}),
    ] {
        let (server, mut provider) = setup_with(json!({
            "fallbacks":[{"model":"explicit","cyber_access_program":"standard"}]
        }));
        provider.prepared.take();
        let serve = async {
            let mut peer = server.connect_program(true).await;
            let list = peer.read("model/list").await;
            peer.reply(
                &list,
                json!({"data":[
                {"model":"test","availableAccessPrograms":{"cyber":["daybreakBlue"]}}
            ],"nextCursor":"same"}),
            )
            .await;
            let more = peer.read("model/list").await;
            peer.reply(&more, invalid).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.prepare(), serve)
        })
        .await
        .unwrap();
        result.unwrap();
        let routes = provider.routes.lock().unwrap();
        assert!(!routes[0].pass_cyber_tier);
        assert!(routes[1].pass_cyber_tier);
        assert_eq!(routes[1].cyber_tier, CyberTier::Standard);
        assert!(provider.available_models.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cancelled_stage_does_not_restart_daemon_discovery() {
    let (server, _) = setup();
    let dir = server._dir.path();
    let mut provider = CodexCliProvider::new("test".into(), None);
    provider.connector.binary = dir.join("codex");
    crate::test_support::write_executable_script(
        &provider.connector.binary,
        r#"#!/bin/sh
echo "$3" >> "$0.calls"
case "$3" in
    version) echo '{"status":"notRunning"}' ;;
    start)
        : > "$0.starting"
        while [ -e "$0" ] && [ ! -e "$0.release" ]; do sleep 0.01; done
        printf '{"status":"started","socketPath":"%s.sock"}\n' "$0" ;;
    *) exit 1 ;;
esac
"#,
    );
    timeout(Duration::from_secs(5), async {
        // Drop the first waiter while the start command still holds the
        // discovery lock, before it has returned the socket path.
        tokio::select! {
            result = provider.prepare() => panic!("early preparation: {result:?}"),
            () = async {
                while !dir.join("codex.starting").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        fs::write(dir.join("codex.release"), []).unwrap();
        let page = json!({"data":[
            {"model":"test","availableAccessPrograms":{"cyber":["daybreakBlue"]}}
        ]});
        let (result, ()) = tokio::join!(provider.prepare(), server.catalog(page));
        result.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("codex.calls")).unwrap(),
        "version\nstart\n"
    );
    assert_eq!(
        provider.routes.lock().unwrap()[0].cyber_tier,
        CyberTier::DaybreakBlue
    );
}

#[tokio::test]
async fn cancelled_stage_leaves_catalog_request_with_the_review() {
    async fn finish_init(peer: &mut Peer, init: &Value) -> Value {
        peer.reply(init, json!({"userAgent":"test"})).await;
        peer.read("initialized").await;
        peer.read("model/list").await
    }

    for (during_init, resume) in [(true, true), (true, false), (false, true), (false, false)] {
        let (server, mut provider) = setup();
        provider.prepared.take();
        let provider = Arc::new(provider);
        let stage = tokio::spawn({
            let provider = provider.clone();
            async move { provider.prepare().await }
        });
        let mut peer = timeout(Duration::from_secs(5), server.accept())
            .await
            .unwrap();
        let init = peer.read("initialize").await;
        let request = if during_init {
            None
        } else {
            Some(finish_init(&mut peer, &init).await)
        };
        stage.abort();
        assert!(stage.await.unwrap_err().is_cancelled());
        if resume {
            let list = match request {
                Some(list) => list,
                None => finish_init(&mut peer, &init).await,
            };
            peer.reply(
                &list,
                json!({"data":[
                    {"model":"test","availableAccessPrograms":{"cyber":["daybreakBlue"]}}
                ]}),
            )
            .await;
            timeout(Duration::from_secs(5), provider.prepare())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                provider.routes.lock().unwrap()[0].cyber_tier,
                CyberTier::DaybreakBlue
            );
        }
        drop(provider);
        let end = timeout(Duration::from_secs(5), peer.0.next())
            .await
            .unwrap();
        assert!(matches!(
            end,
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));
    }
}

#[tokio::test]
async fn configured_program_substitutions_fail_at_each_protocol_boundary() {
    for phase in ["thread/start", "turn/start", "collect"] {
        let (server, provider) = setup_with(json!({
            "effort":"medium", "cyber_access_program":"standard"
        }));
        let serve = async {
            let mut peer = server.connect_program(true).await;
            if phase == "thread/start" {
                peer.read("thread/start").await;
                peer.send(json!({"method":"configWarning","params":{
                    "summary":"ignored `access_programs.cyber`"
                }}))
                .await;
                return;
            }
            peer.start("a", |_| {}).await;
            let turn = peer.read("turn/start").await;
            if phase == "collect" {
                peer.ack(&turn, "one").await;
            }
            peer.event(
                "a",
                "one",
                "warning",
                json!({
                    "message":"changed `cyber_access_program`"
                }),
            )
            .await;
            if phase == "turn/start" {
                peer.ack(&turn, "one").await;
            }
            let cancel = peer.read("turn/interrupt").await;
            assert_eq!(cancel["params"]["turnId"], "one");
            peer.reply(&cancel, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("did not accept the configured cyber tier"),
            "{phase}: {err}"
        );
    }
}

#[tokio::test]
async fn nonterminal_policy_error_waits_for_the_actual_outcome() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.ack(&turn, "one").await;
        peer.event(
            "a",
            "one",
            "error",
            json!({
                "willRetry":false,"error":{"codexErrorInfo":"cyberPolicy"}
            }),
        )
        .await;
        peer.answer("a", "one", "completed").await;
        peer.done("a", "one").await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().content.as_deref(), Some("completed"));
}

#[tokio::test]
async fn missing_stage_id_prevents_a_fallback_request() {
    let (server, provider) = setup_with(json!({
        "effort":"medium","fallbacks":[{"model":"alternate"}]
    }));
    let mut req = request();
    req.conversation_id = None;
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.send(json!({"id":turn["id"],"error":{
            "data":{"codexErrorInfo":"cyberPolicy"}
        }}))
        .await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    let err = result.unwrap_err().to_string();
    assert!(err.contains("requires a stage conversation ID"), "{err}");
}

#[tokio::test]
async fn exhausted_routes_recommend_only_untried_catalog_options() {
    let (server, mut provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    provider.prepared.take();
    let serve = async {
        server
            .catalog(json!({"data":[
                {"model":"test","availableAccessPrograms":{"cyber":["standard"]}},
                {"model":"alternate","availableAccessPrograms":{"cyber":["standard"]}},
                {"model":"candidate","availableAccessPrograms":{"cyber":["daybreakBlue"]}},
                {"model":"other","availableAccessPrograms":{"cyber":["standard"]}}
            ]}))
            .await;
        for (model, effort) in [("test", "medium"), ("alternate", "high")] {
            let mut peer = server.connect_program(true).await;
            peer.start_route("a", model, effort, |_| {}).await;
            let turn = peer.read("turn/start").await;
            peer.send(json!({"id":turn["id"],"error":{
                "data":{"codexErrorInfo":"cyberPolicy"}
            }}))
            .await;
        }
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("no further configured Codex fallback after alternate"),
        "{err}"
    );
    assert!(err.contains("candidate (daybreak_blue)"), "{err}");
    assert!(err.contains("[[ai.codex_cli.fallbacks]]"), "{err}");
    assert!(!err.contains("other (standard)"), "{err}");
}

#[tokio::test]
async fn routes_use_their_own_program_effort_and_token_counts() {
    let (server, mut provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    provider.prepared.take();
    provider.connector.binary = server._dir.path().join("codex");
    let client = async {
        let mut req = request();
        let answer = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(answer.content.as_deref(), Some("result"));
        assert_eq!(answer.usage.as_ref().unwrap().total_tokens, 34);
        let provenance = provider.response_provenance(&req).unwrap();
        assert_eq!(provenance.answer_model, "alternate");
        assert_eq!(provenance.usage_by_model[0].1.total_tokens, 12);
        assert_eq!(provenance.usage_by_model[1].1.total_tokens, 22);
        req.messages.push(answer.to_assistant_message());
        req.messages
            .push(serde_json::from_value(json!({"role":"user","content":"continue"})).unwrap());
        let reply = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("finished"));
        assert_eq!(provider.response_model(&req), "test");
    };
    let serve = async {
        server.catalog(json!({"data":[
            {"model":"test","availableAccessPrograms":{"cyber":["standard"]}},
            {"model":"alternate","availableAccessPrograms":{"cyber":["daybreakBlue","standard"]}}
        ]})).await;
        let mut peer = server.connect_program(true).await;
        peer.start("a", |_| {}).await;
        let turn = peer.read("turn/start").await;
        assert_eq!(turn["params"]["cyberAccessProgram"], "standard");
        peer.ack(&turn, "one").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":10,"outputTokens":2}}
            }),
        )
        .await;
        peer.answer("a", "one", "visible text token=testhidden")
            .await;
        peer.answer("other", "one", "unrelated").await;
        peer.event(
            "a",
            "one",
            "item/completed",
            json!({
                "item":{"type":"reasoning","text":"private"}
            }),
        )
        .await;
        peer.event(
            "a",
            "one",
            "item/agentMessage/delta",
            json!({"delta":"unfinished"}),
        )
        .await;
        peer.send(json!({"method":"turn/completed","params":{"threadId":"a","turn":{
            "id":"one","status":"failed","error":{"codexErrorInfo":"cyberPolicy","message":"refused"}
        }}})).await;
        let mut other = server.connect_program(true).await;
        other.start_route("b", "alternate", "high", |_| {}).await;
        let next = other.read("turn/start").await;
        assert_eq!(next["params"]["cyberAccessProgram"], "daybreakBlue");
        let prompt = next["params"]["input"][0]["text"].as_str().unwrap();
        for visible in ["initial-question", "visible text", "unfinished"] {
            assert!(prompt.contains(visible), "{visible}");
        }
        for excluded in ["testhidden", "unrelated", "private"] {
            assert!(!prompt.contains(excluded), "{excluded}");
        }
        other.ack(&next, "two").await;
        other
            .event(
                "b",
                "two",
                "thread/tokenUsage/updated",
                json!({
                    "tokenUsage":{"total":{"inputTokens":20,"outputTokens":2}}
                }),
            )
            .await;
        other.answer("b", "two", "result").await;
        other.done("b", "two").await;
        let mut primary = server.connect_program(true).await;
        primary.start("c", |_| {}).await;
        let last = primary.read("turn/start").await;
        assert_eq!(last["params"]["cyberAccessProgram"], "standard");
        let prompt = last["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("result") && !prompt.contains("unfinished"));
        primary.ack(&last, "three").await;
        primary.answer("c", "three", "finished").await;
        primary.done("c", "three").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn continuation_sends_only_tool_results_and_charges_only_new_tokens() {
    let (server, provider) = setup_with(json!({
        "effort":"medium","cyber_access_program":"daybreak_red"
    }));
    let client = async {
        let mut req = follow_up(&provider).await;
        let stage = req.conversation_id.unwrap();
        let second = provider.generate_content(req.clone()).await.unwrap();
        let usage = second.usage.as_ref().unwrap();
        assert_eq!(usage.prompt_tokens, 120);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.cached_tokens, Some(100));
        assert_eq!(usage.total_tokens, 124);
        req.messages.push(second.to_assistant_message());
        req.messages.push(
            serde_json::from_value(json!({
                "role":"tool","tool_call_id":"c2","content":"last-result"
            }))
            .unwrap(),
        );
        let answer = provider.generate_content(req).await.unwrap();
        assert_eq!(answer.content.as_deref(), Some("final"));
        let usage = answer.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 130);
        assert_eq!(usage.completion_tokens, 7);
        assert_eq!(usage.cached_tokens, Some(115));
        assert_eq!(usage.total_tokens, 137);
        assert!(
            provider
                .connector
                .resolve()
                .await
                .unwrap()
                .take(stage)
                .is_none()
        );
    };
    let serve = async {
        let mut peer = server.connect_program(true).await;
        let role = peer.start("a", |_| {}).await;
        assert!(role.ends_with(crate::ai::cli_common::TEXT_TOOL_REPLY));
        assert_eq!(role.matches("RESPONSE FORMAT").count(), 1);
        tool_call(&mut peer).await;
        let second = peer.read("turn/start").await;
        assert_eq!(second["params"]["cyberAccessProgram"], "daybreakRed");
        let prompt = second["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("tool-response"));
        assert!(!prompt.contains("original-system"));
        assert!(!prompt.contains("initial-question"));
        assert!(!prompt.contains("<available_tools>"));
        assert!(!prompt.contains("RESPONSE FORMAT"));
        peer.ack(&second, "two").await;
        peer.answer("a", "two", "abandoned answer").await;
        peer.event("a", "two", "error", json!({"willRetry": true}))
            .await;
        peer.answer("a", "two",
            r#"{"tool_calls":[{"id":"c2","function_name":"git_show","arguments":{"object":"HEAD~1"}}]}"#
        ).await;
        peer.answer("a", "one", "stale").await;
        peer.answer("b", "two", "unrelated").await;
        peer.event(
            "a",
            "two",
            "item/completed",
            json!({
                "item":{"type":"agentMessage","phase":"commentary","text":"not final"}
            }),
        )
        .await;
        let totals = json!({"inputTokens":220,"outputTokens":14,"cachedInputTokens":180});
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":totals}}),
        )
        .await;
        peer.done("a", "two").await;
        let third = peer.read("turn/start").await;
        let prompt = third["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("last-result"));
        for earlier in [
            "tool-response",
            "initial-question",
            "original-system",
            "git_show",
        ] {
            assert!(!prompt.contains(earlier));
        }
        peer.ack(&third, "three").await;
        peer.answer("a", "three", r#"{"content":"final"}"#).await;
        peer.event(
            "a",
            "three",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":350,"outputTokens":21,"cachedInputTokens":295}}
            }),
        )
        .await;
        peer.done("a", "three").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn large_final_answer_survives_background_decoding() {
    let (server, provider) = setup();
    let answer = "large reply".repeat(12_000);
    let serve = async {
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.answer("a", "one", &answer).await;
        peer.done("a", "one").await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().content.as_ref(), Some(&answer));
}

#[tokio::test]
async fn unacknowledged_submission_is_not_replayed() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        peer.read("turn/start").await;
        peer.answer("a", "one", "partial").await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        let _ = peer.0.next().await;
    };
    let (result, ()) = timeout(Duration::from_secs(40), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert!(error.to_string().contains("acceptance unknown"));
    assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
}

#[tokio::test]
async fn shutdown_waits_for_cancelled_directory_creation() {
    use super::super::protocol;
    use futures_util::FutureExt;

    let stop = tokio::sync::watch::Sender::new(false);
    let (created, path) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let creating = protocol::WorkingDir::create_with(&stop, move || {
        let dir = tempdir()?;
        created.send(dir.path().to_owned()).unwrap();
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(dir)
    });
    // Drop the waiter after dispatch, before the directory can be handed off.
    assert!(creating.now_or_never().is_none());
    let path = path.await.unwrap();
    assert!(path.exists());
    let mut drain = Box::pin(protocol::drain(&stop));
    assert!(drain.as_mut().now_or_never().is_none());
    release.send(()).unwrap();
    timeout(Duration::from_secs(5), drain).await.unwrap();
    assert!(!path.try_exists().unwrap());
}

#[tokio::test]
async fn shutdown_cancels_pending_discovery_and_refuses_late_spawns() {
    use super::super::protocol;
    let stop = tokio::sync::watch::Sender::new(false);
    let (started, ready) = tokio::sync::oneshot::channel();
    let task = protocol::run_subprocess(stop.subscribe(), async {
        started.send(()).unwrap();
        std::future::pending::<Result<()>>().await
    });
    let (result, ()) = tokio::join!(task, async {
        ready.await.unwrap();
        protocol::drain(&stop).await;
        assert_eq!(stop.receiver_count(), 0);
    });
    assert!(result.is_err());
    let late = protocol::run_subprocess::<()>(stop.subscribe(), async {
        panic!("started a new subprocess after shutdown")
    });
    assert!(late.await.is_err());
}

#[tokio::test]
async fn startup_failure_interrupts_only_unfinished_turns() {
    for case in ["interrupted", "unknown", "completed", "overflow"] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.connect().await;
            peer.start("a", |r| r["approvalPolicy"] = json!("on-request"))
                .await;
            let start = peer.read("turn/start").await;
            if case == "overflow" {
                for _ in 0..65 {
                    peer.answer("a", "one", "early").await;
                }
            } else {
                peer.expect_rejection(&start).await;
            }
            peer.done("a", "other").await;
            let done = matches!(case, "completed" | "overflow");
            if done {
                peer.done("a", "one").await;
            }
            peer.ack(&start, "one").await;
            if done {
                assert!(!matches!(peer.0.next().await, Some(Ok(Message::Text(_)))));
                return;
            }
            let cancel = peer.read("turn/interrupt").await;
            assert_eq!(cancel["params"], json!({"threadId":"a","turnId":"one"}));
            peer.expect_rejection(&cancel).await;
            if case == "interrupted" {
                peer.reply(&cancel, json!({})).await;
            }
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
        let reason = if case == "overflow" {
            "limit exceeded"
        } else {
            "interaction"
        };
        assert!(error.to_string().contains(reason));
        assert_eq!(
            error.to_string().contains("termination unknown"),
            case == "unknown"
        );
    }
}

async fn replay(server: &Server) {
    let mut second = server.thread("b").await;
    let next = second.read("turn/start").await;
    let text = next["params"]["input"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("initial-question")
            && text.contains("<assistant>")
            && text.contains("original-system")
            && text.contains("git_show")
            && text.contains("c1")
            && text.contains("tool-response")
    );
    second.ack(&next, "two").await;
    second.answer("b", "two", r#"{"content":"final"}"#).await;
    second
        .event(
            "b",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":70,"outputTokens":4}}}),
        )
        .await;
    second.done("b", "two").await;
}

#[tokio::test]
async fn retry_without_fresh_totals_cannot_continue_the_thread() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":100,"outputTokens":10}}}),
        )
        .await;
        peer.event("a", "one", "error", json!({"willRetry":true}))
            .await;
        peer.answer(
            "a",
            "one",
            r#"{"tool_calls":[{"id":"c1","function_name":"git_show","arguments":{}}]}"#,
        )
        .await;
        peer.done("a", "one").await;
    };
    let req = request();
    let stage = req.conversation_id.unwrap();
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    let reply = result.unwrap();
    assert!(reply.tool_calls.is_some());
    assert!(reply.usage.is_none());
    assert!(
        provider
            .connector
            .resolve()
            .await
            .unwrap()
            .take(stage)
            .is_none()
    );
}

#[tokio::test]
async fn missing_totals_or_repaired_calls_require_fresh_history() {
    for (calls, totals) in [
        (
            json!([{"id":"c1","function_name":"git_show","arguments":{}}]),
            None,
        ),
        (
            json!([{"id":"c1","function_name":"git_show","arguments":{}}]),
            Some(json!({"inputTokens":10})),
        ),
        (
            json!([{"id":"c1"}, {"function_name":"git_show","arguments":{}}]),
            Some(json!({"inputTokens":100,"outputTokens":10})),
        ),
        (
            json!([{"id":"c1","function_name":"git_show","arguments":{}},{"id":"c1","function_name":"git_show","arguments":{}}]),
            Some(json!({"inputTokens":100,"outputTokens":10})),
        ),
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let first = peer.read("turn/start").await;
            peer.ack(&first, "one").await;
            peer.answer("a", "one", &json!({"tool_calls":calls}).to_string())
                .await;
            if let Some(total) = totals {
                peer.event(
                    "a",
                    "one",
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"total":total}}),
                )
                .await;
            }
            peer.done("a", "one").await;
            replay(&server).await;
        };
        let client = async {
            let mut req = request();
            let reply = provider.generate_content(req.clone()).await.unwrap();
            req.messages.push(reply.to_assistant_message());
            for call in reply.tool_calls.unwrap() {
                req.messages.push(
                    serde_json::from_value(json!({
                        "role":"tool","tool_call_id":call.id,"content":"tool-response"
                    }))
                    .unwrap(),
                );
            }
            let result = provider.generate_content(req).await.unwrap();
            assert_eq!(result.usage.unwrap().total_tokens, 74);
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn upgrade_errors_preserve_http_status_but_not_the_body() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let retry_after = crate::ai::DEFAULT_RETRY_AFTER;
    for (code, class) in [
        (429, AiErrorClass::RateLimit { retry_after }),
        (503, AiErrorClass::Transient { retry_after }),
        (521, AiErrorClass::Transient { retry_after }),
        (522, AiErrorClass::Transient { retry_after }),
        (523, AiErrorClass::Transient { retry_after }),
        (529, AiErrorClass::Transient { retry_after }),
        (507, AiErrorClass::Transient { retry_after }),
        (525, AiErrorClass::Transient { retry_after }),
        (530, AiErrorClass::Transient { retry_after }),
        (401, AiErrorClass::Fatal),
    ] {
        let (server, provider) = setup();
        let serve = async {
            let (stream, _) = server.listener.accept().await.unwrap();
            let mut request = BufReader::new(stream).lines();
            while !request.next_line().await.unwrap().unwrap().is_empty() {}
            let mut stream = request.into_inner().into_inner();
            let reply = format!("HTTP/1.1 {code} Error\r\nContent-Length: 7\r\n\r\nprivate");
            stream.write_all(reply.as_bytes()).await.unwrap();
        };
        let (reply, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let err = reply.unwrap_err();
        assert_eq!(classify_ai_error(&err), class);
        assert!(!format!("{err:#}").contains("private"));
    }
}

#[tokio::test]
async fn validation_feedback_after_bad_json_does_not_replay_the_prompt() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let first = peer.read("turn/start").await;
        peer.ack(&first, "one").await;
        peer.answer(
            "a",
            "one",
            r#"{"tool_calls":[{"id":"x","function_name":"git_show","arguments":{}}]}trailing"#,
        )
        .await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":100,"outputTokens":10}}}),
        )
        .await;
        peer.done("a", "one").await;
        let second = peer.read("turn/start").await;
        let prompt = second["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("please fix JSON"));
        assert!(!prompt.contains("initial-question"));
        assert!(!prompt.contains("git_show"));
        peer.ack(&second, "two").await;
        peer.answer("a", "two", r#"{"content":"final"}"#).await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":220,"outputTokens":14}}}),
        )
        .await;
        peer.done("a", "two").await;
    };
    let client = async {
        let mut req = request();
        let answer = provider.generate_content(req.clone()).await.unwrap();
        assert!(answer.tool_calls.is_none());
        req.messages.push(answer.to_assistant_message());
        req.messages.push(
            serde_json::from_value(json!({"role":"user","content":"please fix JSON"})).unwrap(),
        );
        let response = provider.generate_content(req).await.unwrap();
        assert_eq!(response.content.as_deref(), Some("final"));
        assert_eq!(response.usage.unwrap().total_tokens, 124);
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn no_tool_instructions_for_a_plain_request() {
    let (server, provider) = setup();
    let mut req = request();
    req.tools = None;
    let expected = crate::ai::cli_common::build_prompt(&req);
    let serve = async {
        let mut peer = server.connect().await;
        let role = peer.start("a", |_| {}).await;
        assert!(!role.contains("RESPONSE FORMAT"));
        let turn = peer.read("turn/start").await;
        assert_eq!(turn["params"]["input"][0]["text"], expected);
        peer.ack(&turn, "one").await;
        peer.answer("a", "one", "done").await;
        peer.done("a", "one").await;
    };
    let (answer, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    assert_eq!(answer.unwrap().content.as_deref(), Some("done"));
}

#[tokio::test]
async fn unused_continuation_expires_without_another_call() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.connect().await;
        let mut cwd = PathBuf::new();
        peer.start("a", |reply| {
            cwd = PathBuf::from(reply["cwd"].as_str().unwrap());
        })
        .await;
        tool_call(&mut peer).await;
        (peer, cwd)
    };
    let (req, (mut peer, cwd)) = timeout(Duration::from_secs(5), async {
        tokio::join!(follow_up(&provider), serve)
    })
    .await
    .unwrap();

    assert!(tokio::fs::try_exists(&cwd).await.unwrap());
    tokio::time::pause();
    tokio::time::advance(RETAIN + Duration::from_secs(1)).await;
    // Auto-advancing a paused clock can expire the read timeout before
    // the OS has delivered EOF on the real Unix socket.
    tokio::time::resume();
    let closed = timeout(Duration::from_secs(5), peer.0.next())
        .await
        .unwrap();
    assert!(matches!(
        closed,
        None | Some(Err(_) | Ok(Message::Close(_)))
    ));
    let daemon = provider.connector.resolve().await.unwrap();
    assert!(daemon.take(req.conversation_id.unwrap()).is_none());
    timeout(Duration::from_secs(5), async {
        while tokio::fs::try_exists(&cwd).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn configured(options: Value) -> CodexCliProvider {
    let settings: Option<crate::settings::CodexCliSettings> =
        serde_json::from_value(options).unwrap();
    let provider = CodexCliProvider::new("test".into(), settings.as_ref());
    provider.prepared.set(()).unwrap();
    provider
}

#[test]
fn cache_identity_is_independent_of_daemon_startup() {
    let plain = configured(Value::Null);
    let default = configured(json!({"effort":"medium"}));
    let running_only = configured(json!({"effort":"medium","auto_start":false}));
    assert!(plain.connector.auto_start && default.connector.auto_start);
    assert!(!running_only.connector.auto_start);
    assert!(plain.cache_identity().contains("transport=daemon-v1"));
    assert_ne!(plain.cache_identity(), default.cache_identity());
    assert_eq!(default.cache_identity(), running_only.cache_identity());
    assert!(matches!(
        *default.connector.state.try_lock().unwrap(),
        Discovery::Empty
    ));
    assert!(
        serde_json::from_value::<crate::settings::CodexCliSettings>(json!({"transport":"exec"}))
            .is_err()
    );
}

#[cfg(feature = "cache")]
#[tokio::test]
async fn cached_explicit_tier_reply_does_not_require_a_running_daemon() {
    use crate::ai::cache::CachingAiProvider;

    let dir = tempdir().unwrap();
    let path = dir.path().join("responses.db");
    let path = path.to_str().unwrap();
    let options = json!({"effort":"medium", "cyber_access_program":"standard"});
    let (server, provider) = setup_with(options.clone());
    let cached = CachingAiProvider::new(Arc::new(provider), path, 30)
        .await
        .unwrap();
    let req = request();
    let serve = async {
        let mut peer = server.connect_program(true).await;
        peer.start("a", |_| {}).await;
        let turn = peer.read("turn/start").await;
        peer.ack(&turn, "one").await;
        peer.answer("a", "one", "final").await;
        peer.done("a", "one").await;
    };
    let (first, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(cached.generate_content(req.clone()), serve)
    })
    .await
    .unwrap();
    assert_eq!(first.unwrap().content.as_deref(), Some("final"));
    drop(cached);

    let mut offline = configured(options);
    offline.prepared.take();
    offline.connector.binary = dir.path().join("unavailable");
    let offline = Arc::new(offline);
    let replay = CachingAiProvider::new(offline.clone(), path, 30)
        .await
        .unwrap();
    let hit = replay.generate_content(req).await.unwrap();
    assert_eq!(hit.content.as_deref(), Some("final"));
    assert!(offline.prepared.get().is_none());
    assert!(matches!(
        *offline.connector.state.lock().await,
        Discovery::Empty
    ));
}

#[tokio::test]
async fn thread_disables_only_named_mcp_servers_without_copying_config() {
    for supported in [true, false] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.connect().await;
            let read = peer.read("config/read").await;
            assert_eq!(read["params"]["includeLayers"], false);
            if supported {
                let mut settings = json!({"config":{
                    "mcp_servers":{
                        "read_only-2":{"command":"private-setting"},
                        "vendor/tool:@one":{},
                        "bad.name":{"args":["private-setting"]},
                        "":{}
                    },
                    "model":"private-setting"
                }});
                for n in 0..300 {
                    settings["config"]["mcp_servers"][format!("s{n:03}")] = json!({});
                }
                peer.reply(&read, settings).await;
            } else {
                peer.send(json!({"id":read["id"],"error":{"code":-32601}}))
                    .await;
            }
            let start = peer.read_raw("thread/start").await;
            assert_eq!(read["params"]["cwd"], start["params"]["cwd"]);
            let config = &start["params"]["config"];
            assert!(!start.to_string().contains("private-setting"));
            assert!(!config.to_string().contains("bad.name"));
            assert!(config["mcp_servers..enabled"].is_null());
            for name in ["read_only-2", "vendor/tool:@one", "s000", "s299"] {
                assert_eq!(
                    config[format!("mcp_servers.{name}.enabled")].as_bool(),
                    supported.then_some(false)
                );
            }
            peer.send(json!({"id":start["id"],"error":{"code":-32602}}))
                .await;
        };
        let (result, ()) = tokio::join!(provider.generate_content(request()), serve);
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn simultaneous_stages_get_independent_threads() {
    let (server, provider) = setup();
    let serve = async {
        let mut a = server.thread("a").await;
        let mut b = server.thread("b").await;
        for (peer, id) in [(&mut a, "a"), (&mut b, "b")] {
            let req = peer.read("turn/start").await;
            assert_eq!(req["params"]["threadId"], id);
            let text = req["params"]["input"][0]["text"].as_str().unwrap();
            peer.ack(&req, "one").await;
            peer.answer(id, "one", text).await;
            peer.done(id, "one").await;
        }
    };
    let mut req1 = request();
    req1.system = Some("shared".repeat(8192));
    let mut req2 = request();
    req2.system.clone_from(&req1.system);
    req2.messages[0].content = Some("second-question".into());
    let (a, b, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            provider.generate_content(req1),
            provider.generate_content(req2),
            serve
        )
    })
    .await
    .unwrap();
    assert!(a.unwrap().content.unwrap().contains("initial-question"));
    assert!(b.unwrap().content.unwrap().contains("second-question"));
}

#[tokio::test]
async fn changed_prefix_or_tools_require_a_new_full_prompt() {
    for edit in ["history", "system", "tools", "stage", "reply"] {
        let (server, provider) = setup();
        let client = async {
            let mut req = follow_up(&provider).await;
            match edit {
                "history" => req.messages[0].content = Some("updated-question".into()),
                "system" => req.system = Some("updated-system".into()),
                "tools" => req.tools = None,
                "stage" => req.conversation_id = Some(Uuid::new_v4()),
                "reply" => req.messages[1].content = Some("different-answer".into()),
                _ => unreachable!(),
            }
            provider.generate_content(req).await.unwrap();
        };
        let serve = async {
            let mut first = server.thread("a").await;
            tool_call(&mut first).await;
            let mut second = server.thread("b").await;
            let next = second.read("turn/start").await;
            let prompt = next["params"]["input"][0]["text"].as_str().unwrap();
            assert!(prompt.contains("<system>"));
            assert!(prompt.contains("<assistant>"));
            assert!(prompt.contains("tool-response"));
            assert_eq!(prompt.contains("<available_tools>"), edit != "tools");
            second.ack(&next, "two").await;
            second.answer("b", "two", "final").await;
            second.done("b", "two").await;
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn reject_substitutions_before_sending_the_patch() {
    for (key, value) in [
        ("model", json!("other")),
        ("reasoningEffort", json!("low")),
        ("approvalPolicy", json!("untrusted")),
        ("sandbox", json!({"type":"readOnly","networkAccess":true})),
        ("sandbox", json!({"type":"workspaceWrite"})),
        ("thread", json!({"id":"a","ephemeral":false})),
        (
            "thread",
            json!({"id":"a","ephemeral":true,"forkedFromId":"prior"}),
        ),
        (
            "thread",
            json!({"id":"a","ephemeral":true,"turns":[{"id":"prior"}]}),
        ),
        ("cwd", json!("/not-the-requested-dir")),
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.connect().await;
            peer.start("a", |reply| reply[key] = value).await;
            assert!(!matches!(peer.0.next().await, Some(Ok(Message::Text(_)))));
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert_eq!(classify_ai_error(&result.unwrap_err()), AiErrorClass::Fatal);
    }
}

#[tokio::test]
async fn dropping_before_submission_does_not_start_a_turn() {
    use futures_util::FutureExt;

    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, true),
            server.thread("a")
        );
        // On the single-thread runtime, drop the caller after its first
        // poll, before a detached submission task could have run.
        let turn = thread
            .unwrap()
            .run("prompt".into(), Attempt::new(&route, &request()));
        assert!(turn.now_or_never().is_none());
        assert!(!matches!(peer.0.next().await, Some(Ok(Message::Text(_)))));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancel_during_start_interrupts_only_the_acknowledged_turn() {
    let (server, provider) = setup();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
    let provider = crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider::new(
        Arc::new(provider),
        semaphore.clone(),
    );
    timeout(Duration::from_secs(5), async {
        let pending = tokio::spawn(async move { provider.generate_content(request()).await });
        let mut peer = server.thread("thread").await;
        let first = peer.read("turn/start").await;
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        assert!(semaphore.try_acquire().is_err());
        peer.ack(&first, "my-turn").await;
        let stop = peer.read("turn/interrupt").await;
        assert_eq!(
            stop["params"],
            json!({"threadId":"thread","turnId":"my-turn"})
        );
        assert!(semaphore.try_acquire().is_err());
        peer.reply(&stop, json!({})).await;
        let _next = semaphore.acquire().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dropping_an_active_turn_interrupts_it_before_releasing_shutdown() {
    let (server, provider) = setup();
    let stop = tokio::sync::watch::Sender::new(false);
    timeout(Duration::from_secs(5), async {
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, true),
            server.thread("a")
        );
        let pending = tokio::spawn(thread.unwrap().run_until(
            "prompt".into(),
            Attempt::new(&route, &request()),
            stop.subscribe(),
        ));
        let start = peer.read("turn/start").await;
        peer.ack(&start, "active").await;
        // The pong proves the client has processed the acknowledgement
        // and polled the socket again to collect the turn.
        peer.0.send(Message::Ping(vec![1].into())).await.unwrap();
        assert!(matches!(peer.0.next().await, Some(Ok(Message::Pong(_)))));
        pending.abort();
        assert!(matches!(pending.await, Err(err) if err.is_cancelled()));
        let interrupt = peer.read("turn/interrupt").await;
        assert_eq!(
            interrupt["params"],
            json!({"threadId":"a","turnId":"active"})
        );
        assert_eq!(stop.receiver_count(), 1);
        peer.reply(&interrupt, json!({})).await;
        stop.closed().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn accepted_turn_is_not_retried_without_confirmed_termination() {
    for case in [
        "disconnect",
        "interrupt_failed",
        "interrupted",
        "completed",
        "buffered",
        "completed_during_interrupt",
        "unrelated",
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            let err = json!({"codexErrorInfo":"serverOverloaded"});
            if case == "buffered" {
                peer.event("a", "one", "error", json!({"error":err,"willRetry":false}))
                    .await;
                peer.done("a", "one").await;
                peer.ack(&start, "one").await;
                return;
            }
            peer.ack(&start, "one").await;
            if case == "disconnect" {
                return;
            }
            if case == "completed" {
                peer.send(json!({"method":"turn/completed","params":{
                    "threadId":"a","turn":{"id":"one","status":"failed","error":err}
                }}))
                .await;
                return;
            }
            peer.event("a", "one", "error", json!({"error":err,"willRetry":false}))
                .await;
            let interrupt = peer.read("turn/interrupt").await;
            if case == "interrupted" {
                peer.reply(&interrupt, json!({})).await;
            } else {
                if case == "completed_during_interrupt" {
                    peer.send(json!({"method":"turn/completed","params":{
                        "threadId":"a","turn":{"id":"one","status":"failed","error":err}
                    }}))
                    .await;
                }
                if case == "unrelated" {
                    peer.done("b", "one").await;
                    peer.done("a", "two").await;
                    peer.event(
                        "a",
                        "one",
                        "turn/completed",
                        json!({"turn":{"id":"one","status":"inProgress"}}),
                    )
                    .await;
                }
                peer.send(json!({"id":interrupt["id"],"error":err})).await;
            }
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let err = result.unwrap_err();
        if matches!(
            case,
            "interrupted" | "completed" | "buffered" | "completed_during_interrupt"
        ) {
            assert!(matches!(
                classify_ai_error(&err),
                AiErrorClass::Transient { .. }
            ));
        } else {
            assert_eq!(classify_ai_error(&err), AiErrorClass::Fatal);
            assert!(err.to_string().contains("termination unknown"), "{err}");
        }
    }
}

#[tokio::test]
async fn unknown_termination_cannot_trigger_session_feedback() {
    struct Session;

    #[async_trait::async_trait]
    impl crate::ai::LlmSession for Session {
        type Output = ();
        fn system_prompt(&self) -> String {
            "system".into()
        }
        fn initial_user_prompt(&self) -> String {
            "question".into()
        }
        async fn call_tool(&mut self, _: &str, _: Value) -> Result<Value> {
            unreachable!()
        }
        fn validate(
            &mut self,
            _: &crate::ai::AiResponse,
        ) -> Result<(), crate::ai::ValidationError> {
            unreachable!()
        }
    }

    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.event(
            "a",
            "one",
            "error",
            json!({
                "error":{"message":"request blocked: MALFORMED_FUNCTION_CALL"},
                "willRetry":false
            }),
        )
        .await;
        let interrupt = peer.read("turn/interrupt").await;
        peer.send(json!({"id":interrupt["id"],"error":{"message":"failed"}}))
            .await;
        tokio::select! {
            _ = server.listener.accept() => panic!("unexpected session retry"),
            _ = peer.0.next() => (),
        }
    };
    let run = async {
        let runner = crate::ai::SessionRunner::new(&provider);
        let err = runner.run(&mut Session).await.err().unwrap();
        assert!(
            format!("{err:#}").contains("termination unknown"),
            "{err:#}"
        );
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(run, serve);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn conflicting_ids_do_not_complete_the_turn() {
    for (direct, nested) in [("current", "stale"), ("stale", "current")] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            peer.ack(&start, "current").await;
            peer.answer("a", "current", "partial").await;
            peer.event(
                "a",
                direct,
                "turn/completed",
                json!({
                    "turn":{"id":nested,"status":"completed"}
                }),
            )
            .await;
            let interrupt = peer.read("turn/interrupt").await;
            assert_eq!(interrupt["params"]["turnId"], "current");
            peer.reply(&interrupt, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert!(result.unwrap_err().to_string().contains("conflicting"));
    }
}

#[tokio::test]
async fn errors_keep_their_class_and_do_not_leak_credentials() {
    let transient = AiErrorClass::Transient {
        retry_after: crate::ai::DEFAULT_RETRY_AFTER,
    };
    for (info, expected) in [
        (
            json!("rateLimitExceeded"),
            AiErrorClass::RateLimit {
                retry_after: crate::ai::DEFAULT_RETRY_AFTER,
            },
        ),
        (
            json!({"httpConnectionFailed":{"httpStatusCode":503}}),
            AiErrorClass::Transient {
                retry_after: crate::ai::DEFAULT_RETRY_AFTER,
            },
        ),
        (
            json!({"httpConnectionFailed":{"httpStatusCode":520}}),
            transient,
        ),
        (
            json!({"httpConnectionFailed":{"httpStatusCode":524}}),
            transient,
        ),
        (json!("unauthorized"), AiErrorClass::Fatal),
        (
            json!({"responseStreamDisconnected":{"httpStatusCode":null}}),
            transient,
        ),
        (json!({"responseStreamConnectionFailed":{}}), transient),
        (json!({"httpConnectionFailed":{}}), transient),
        (
            json!({"httpConnectionFailed":{"httpStatusCode":403}}),
            AiErrorClass::Fatal,
        ),
        (
            json!({"httpConnectionFailed":{"httpStatusCode":530}}),
            transient,
        ),
    ] {
        let (server, provider) = setup_with(json!({
            "effort":"medium","fallbacks":[{"model":"unused"}]
        }));
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            peer.send(json!({"id":start["id"],"error":{
                "message":"key=sk-secret token=tok-123", "data":{"codexErrorInfo":info}
            }}))
            .await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let err = result.unwrap_err();
        assert_eq!(classify_ai_error(&err), expected);
        assert!(!format!("{err:#}").contains("tok-123"));
        assert!(!format!("{err:#}").contains("sk-secret"));
    }
}

#[tokio::test]
async fn no_verdict_on_missing_answer_bad_json_or_interactive_request() {
    for case in [
        "empty",
        "malformed",
        "approval",
        "failed",
        "retry_without_answer",
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            peer.ack(&start, "one").await;
            match case {
                "empty" => peer.done("a", "one").await,
                "retry_without_answer" => {
                    peer.answer("a", "one", "abandoned answer").await;
                    peer.event("a", "one", "error", json!({"willRetry":true}))
                        .await;
                    peer.done("a", "one").await;
                }
                "malformed" => peer.0.send(Message::text("{")).await.unwrap(),
                "approval" => {
                    peer.send(json!({"id":97,"method":"item/commandExecution/requestApproval","params":{}})).await;
                    let frame = peer.0.next().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(msg["id"], 97);
                    assert!(msg["error"].is_object());
                }
                "failed" => {
                    peer.answer("a", "one", "partial").await;
                    peer.send(json!({"method":"turn/completed","params":{
                        "threadId":"a","turn":{"id":"one","status":"failed","error":{"message":"failed"}}
                    }})).await;
                }
                _ => unreachable!(),
            }
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn aggregate_reply_limits_interrupt_the_active_turn() {
    for case in ["count", "text", "delta"] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            peer.ack(&start, "one").await;
            if case == "count" {
                for _ in 0..1025 {
                    peer.answer("a", "one", "").await;
                }
            } else {
                let text = "a".repeat(1024 * 1024);
                for _ in 0..8 {
                    peer.answer("a", "one", &text).await;
                }
                if case == "text" {
                    peer.answer("a", "one", "x").await;
                } else {
                    peer.send(json!({"method":"item/agentMessage/delta","params":{
                        "threadId":"a","turnId":"one","delta":"x"
                    }}))
                    .await;
                }
            }
            let cancel = peer.read("turn/interrupt").await;
            assert_eq!(cancel["params"], json!({"threadId":"a","turnId":"one"}));
            peer.reply(&cancel, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(15), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert!(format!("{:#}", result.unwrap_err()).contains("response limit exceeded"));
    }
}

#[tokio::test]
async fn startup_buffers_are_bounded_by_count_and_size() {
    for (count, len) in [(65, 1), (1, 2 * 1024 * 1024)] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            for _ in 0..count {
                peer.answer("a", "one", &"z".repeat(len)).await;
            }
            peer.answer("a", "one", "discarded").await;
            peer.ack(&start, "one").await;
            let cancel = peer.read("turn/interrupt").await;
            assert_eq!(cancel["params"], json!({"threadId":"a","turnId":"one"}));
            peer.reply(&cancel, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("notification limit")
        );
    }
}

#[tokio::test]
async fn unusable_parked_thread_starts_a_fresh_thread_before_submission() {
    use tokio::io::AsyncWriteExt;

    for close in [
        "disconnect",
        "close",
        "half-close",
        "notLoaded",
        "other-thread",
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            match close {
                "disconnect" => return None,
                "close" => peer.0.close(None).await.unwrap(),
                "half-close" => peer.0.get_mut().shutdown().await.unwrap(),
                _ => {
                    let (id, status) = if close == "other-thread" {
                        ("b", "idle")
                    } else {
                        ("a", "notLoaded")
                    };
                    peer.send(json!({"method":"thread/status/changed","params":{
                        "threadId":id,"status":{"type":status}
                    }}))
                    .await;
                }
            }
            // The daemon can still read from a half-closed socket.
            Some(peer)
        };
        timeout(Duration::from_secs(5), async {
            let (req, _old_peer) = tokio::join!(follow_up(&provider), serve);
            let (answer, ()) = tokio::join!(provider.generate_content(req), replay(&server));
            assert_eq!(answer.unwrap().usage.unwrap().total_tokens, 74);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn idle_status_does_not_discard_a_healthy_thread() {
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer.send(json!({"method":"account/rateLimits/updated","params":{}}))
                .await;
            peer.send(json!({"method":"thread/status/changed","params":{
                "threadId":"a","status":{"type":"idle"}
            }}))
            .await;
            peer
        });
        let (answer, ()) = tokio::join!(provider.generate_content(req), async {
            let turn = peer.read("turn/start").await;
            assert_eq!(turn["params"]["threadId"], "a");
            peer.ack(&turn, "two").await;
            peer.answer("a", "two", "final").await;
            peer.done("a", "two").await;
        });
        assert_eq!(answer.unwrap().content.as_deref(), Some("final"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_a_delayed_ack_before_interrupting() {
    use super::super::protocol;
    let (server, provider) = setup();
    let stop = tokio::sync::watch::Sender::new(false);
    let client = async {
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let thread = Thread::start(&daemon.path, &route, true).await.unwrap();
        let trace = Attempt::new(&route, &request());
        let result = thread
            .run_until("prompt".into(), trace, stop.subscribe())
            .await;
        assert!(result.err().unwrap().to_string().contains("cancelled"));
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        let req = peer.read("turn/start").await;
        tokio::time::pause();
        let drain = protocol::drain(&stop);
        tokio::pin!(drain);
        tokio::select! {
            _ = &mut drain => panic!("exited before turn/start reply"),
            _ = tokio::time::sleep(Duration::from_secs(4)) => {}
        }
        tokio::time::resume();
        peer.ack(&req, "one").await;
        let cancel = tokio::select! {
            _ = &mut drain => panic!("exited before interrupt"),
            req = peer.read("turn/interrupt") => req,
        };
        assert_eq!(stop.receiver_count(), 1);
        assert_eq!(cancel["params"], json!({"threadId":"a","turnId":"one"}));
        peer.reply(&cancel, json!({})).await;
        drain.await;
        assert_eq!(stop.receiver_count(), 0);
    };
    // The four seconds of simulated time also count against this timeout.
    timeout(Duration::from_secs(10), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}
