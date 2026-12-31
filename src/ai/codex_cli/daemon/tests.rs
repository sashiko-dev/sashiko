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

mod parents;

use super::*;
use crate::ai::codex_cli::CyberTier;
use crate::ai::{AiErrorClass, AiProvider, classify_ai_error};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::{TempDir, tempdir};
use tokio::net::{UnixListener, UnixStream};
use tokio_tungstenite::tungstenite::handshake::server::Request;
use tokio_tungstenite::{WebSocketStream, accept_hdr_async, tungstenite::Message};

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

// Project prompts may contain the patch itself. They belong in user
// input only after the daemon has confirmed the thread settings.
fn assert_no_review_input(setup: &Value) {
    assert_eq!(setup["params"]["developerInstructions"], "");
    let wire = setup.to_string();
    assert!(!wire.contains("original-system"));
    assert!(!wire.contains("initial-question"));
}

impl Server {
    async fn catalog(&self, page: Value) {
        let mut peer = self.connect().await;
        let request = peer.read("model/list").await;
        assert_eq!(request["params"]["includeHidden"], true);
        assert!(request["params"]["cursor"].is_null());
        peer.reply(&request, page).await;
    }

    async fn accept(&self) -> Peer {
        let (stream, _) = self.listener.accept().await.unwrap();
        let socket = accept_hdr_async(stream, |request: &Request, response| {
            assert_eq!(request.uri().path(), "/rpc");
            Ok(response)
        })
        .await
        .unwrap();
        Peer(socket)
    }

    async fn connect(&self) -> Peer {
        let mut peer = self.accept().await;
        let init = peer.read("initialize").await;
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], true);
        let ignored = init["params"]["capabilities"]["optOutNotificationMethods"]
            .as_array()
            .unwrap();
        assert!(ignored.contains(&json!("thread/started")));
        for method in [
            "thread/status/changed",
            "thread/closed",
            "thread/tokenUsage/updated",
        ] {
            assert!(!ignored.contains(&json!(method)));
        }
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
    async fn tool_reply(&mut self) -> Value {
        let frame = self.0.next().await.unwrap().unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    async fn read_any(&mut self) -> Value {
        let frame = loop {
            let frame = self.0.next().await.unwrap().unwrap();
            if !frame.is_ping() {
                break frame;
            }
            // Flush tungstenite's automatic pong as a managed daemon would.
            self.0.flush().await.unwrap();
        };
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    async fn read(&mut self, method: &str) -> Value {
        let msg = self.read_any().await;
        assert_eq!(msg["method"], method);
        msg
    }

    async fn send(&mut self, msg: Value) {
        self.0.send(Message::text(msg.to_string())).await.unwrap();
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.send(json!({"id":request["id"],"result":result})).await;
    }

    // The actor can accept the queued interrupt just before the terminal
    // frame becomes readable. Only acknowledge cleanup, never a new turn.
    async fn expect_close_after_terminal(&mut self) {
        let mut frame = self.0.next().await;
        if let Some(Ok(Message::Text(text))) = &frame {
            let msg: Value = serde_json::from_str(text).unwrap();
            assert_eq!(msg["method"], "turn/interrupt");
            assert_eq!(msg["params"]["turnId"], "one");
            self.reply(&msg, json!({})).await;
            frame = self.0.next().await;
        }
        assert!(matches!(frame, None | Some(Err(_) | Ok(Message::Close(_)))));
    }

    async fn start(&mut self, id: &str, change: impl FnOnce(&mut Value)) -> String {
        self.start_route(id, "test", Some("medium"), change).await
    }

    async fn start_route(
        &mut self,
        id: &str,
        model: &str,
        effort: Option<&str>,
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
        assert_eq!(p["config"]["model_reasoning_effort"], json!(effort));
        assert!(p.get("daybreakEnabled").is_none());
        assert_eq!(p["config"]["thread_unload_delay_secs"], 0);
        assert_eq!(p["isolatedDynamicTools"], true);
        assert_eq!(p["environments"], json!([]));
        assert!(p["dynamicTools"].is_array());
        let role = p["baseInstructions"].as_str().unwrap();
        assert_no_review_input(&req);
        let mut reply = json!({
            "isolatedDynamicTools":true,
            "thread":{"id":id,"ephemeral":true}, "cwd":p["cwd"], "model":model,
            "approvalPolicy":"never", "reasoningEffort":effort,
            "sandbox":{"type":"readOnly","networkAccess":false}
        });
        change(&mut reply);
        self.reply(&req, reply).await;
        role.to_owned()
    }

    async fn switch_route(&mut self, thread: &str, model: &str, effort: &str) {
        let req = self.read("thread/settings/update").await;
        assert_eq!(
            req["params"],
            json!({
                "threadId":thread, "model":model, "effort":effort
            })
        );
        for (id, applied) in [("unrelated", "other"), (thread, effort)] {
            self.send(json!({"method":"thread/settings/updated","params":{
                "threadId":id, "threadSettings":{"effort":applied}
            }}))
            .await;
        }
        self.reply(&req, json!({})).await;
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

    async fn recorded_failure(&mut self, req: &Value, turn: &str) {
        self.ack(req, turn).await;
        self.send(json!({"method":"turn/completed","params":{
            "threadId":req["params"]["threadId"],"turn":{"id":turn,"status":"failed",
                "error":{"codexErrorInfo":"cyberPolicy","message":"refused"}}
        }}))
        .await;
    }

    async fn done(&mut self, thread: &str, turn: &str) {
        self.send(json!({"method":"turn/completed","params":{
            "threadId":thread,"turn":{"id":turn,"status":"completed"}
        }}))
        .await;
    }
}

static TEST_TOOLS: std::sync::LazyLock<Vec<AiTool>> =
    std::sync::LazyLock::new(|| request().tools.unwrap());

fn request() -> AiRequest {
    serde_json::from_value(json!({
        "system":"original-system",
        "messages":[{"role":"user","content":"initial-question"}],
        "conversation_id":Uuid::new_v4(),
        "tools":[{"name":"git_show","description":"show","parameters":{"type":"object","properties":{"object":{"type":"string"}}}}]
    }))
    .unwrap()
}

#[test]
fn prefix_ends_before_the_first_message() {
    let mut req = request();
    for tools in [true, false] {
        if !tools {
            req.tools = None;
        }
        let (prompt, end) = build_thread_prompt(&req);
        assert!(prompt[..end].contains("original-system"));
        assert!(!prompt.contains("git_show"));
        assert_eq!(prompt[end..], render_turns(&req.messages));
    }
}

fn call(id: Value, call_id: &str) -> Value {
    json!({"method":"item/tool/call","id":id,"params":{
        "threadId":"a","turnId":"one","callId":call_id,"namespace":null,
        "tool":"git_show","arguments":{"object":"HEAD"}
    }})
}

async fn tool_call(peer: &mut Peer) -> Value {
    let turn = peer.read("turn/start").await;
    assert_eq!(turn["params"]["threadId"], "a");
    let prompt = turn["params"]["input"][0]["text"].as_str().unwrap();
    assert!(prompt.contains("original-system"));
    assert!(!prompt.contains("<available_tools>"));
    assert!(!prompt.contains("git_show"));
    peer.event(
        "a",
        "one",
        "thread/tokenUsage/updated",
        json!({
            "tokenUsage":{"total":{"inputTokens":100,"outputTokens":10,"cachedInputTokens":80}}
        }),
    )
    .await;
    // Request IDs are local to the sender, not the connection.
    peer.send(call(turn["id"].clone(), "c1")).await;
    peer.ack(&turn, "one").await;
    turn["id"].clone()
}

async fn malformed_answer(peer: &mut Peer) {
    let turn = peer.read("turn/start").await;
    peer.ack(&turn, "one").await;
    peer.answer("a", "one", r#"{"verdict":"unfinished"#).await;
    peer.event(
        "a",
        "one",
        "thread/tokenUsage/updated",
        json!({
            "tokenUsage":{"total":{"inputTokens":100,"outputTokens":10}}
        }),
    )
    .await;
    peer.done("a", "one").await;
}

async fn after_bad_json(provider: &CodexCliProvider) -> AiRequest {
    let mut req = request();
    let answer = provider.generate_content(req.clone()).await.unwrap();
    req.messages.push(answer.to_assistant_message());
    req.messages
        .push(serde_json::from_value(json!({"role":"user","content":"please repair"})).unwrap());
    req
}

async fn follow_up(provider: &dyn AiProvider) -> AiRequest {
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

#[tokio::test]
async fn turn_start_invalid_json_preserves_decode_cause_chain() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let _turn = peer.read("turn/start").await;
        peer.0
            .send(Message::text("{not-json".to_owned()))
            .await
            .unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains("Codex turn acknowledgement lost"), "{err}");
    assert!(err.contains("invalid JSON from Codex daemon"), "{err}");
    assert!(err.contains("key must be a string"), "{err}");
}

type CapturedLog = (
    tempfile::NamedTempFile,
    tracing::subscriber::DefaultGuard,
    tracing::Dispatch,
);

fn capture_log() -> CapturedLog {
    capture_log_with("debug")
}

fn capture_log_with(filter: &str) -> CapturedLog {
    capture_log_on_write(filter, |_| {})
}

fn capture_log_on_write(
    filter: &str,
    on_write: impl Fn(&str) + Send + Sync + 'static,
) -> CapturedLog {
    use tracing_subscriber::fmt::writer::MakeWriterExt;

    let log = tempfile::NamedTempFile::new().unwrap();
    // With only one dispatch, tracing can cache the interest of whichever
    // test thread first emits an event. Keep per-dispatch filtering.
    let other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_ansi(false)
        .with_writer(log.reopen().unwrap().with_filter(move |meta| {
            on_write(meta.target());
            true
        }))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (log, guard, other)
}

fn waits(log: &tempfile::NamedTempFile, operation: &str) -> Vec<Value> {
    fs::read_to_string(log.path())
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once("ai_wait "))
        .map(|(_, record)| serde_json::from_str::<Value>(record).unwrap())
        .filter(|record| record["operation"] == operation)
        .collect()
}

// A stage may yield to the blocking pool before it enters the gate. Poll
// through those wakeups, leaving the future parked at its first real wait.
async fn poll_until_wait(
    log: &tempfile::NamedTempFile,
    operation: &str,
    mut stage: std::pin::Pin<&mut (impl Future + ?Sized)>,
) -> Value {
    let registered = std::future::poll_fn(|cx| {
        assert!(
            stage.as_mut().poll(cx).is_pending(),
            "stage passed {operation}"
        );
        match waits(log, operation).into_iter().next() {
            Some(record) => std::task::Poll::Ready(record),
            None => std::task::Poll::Pending,
        }
    });
    timeout(Duration::from_secs(5), registered)
        .await
        .unwrap_or_else(|_| panic!("stage never entered {operation}"))
}

#[tokio::test]
async fn traces_prefix_and_permit_waits_before_any_model_call() {
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;
    use tokio::sync::Semaphore;

    let (_server, provider) = setup();
    let provider = Arc::new(provider);
    let limited = ConcurrencyLimitedProvider::new(provider.clone(), Arc::new(Semaphore::new(0)));
    let gated = provider.wrap_before_dispatch(Arc::new(limited), None);
    let (log, _guard, _other) = capture_log();
    let mut first = request();
    first.system = Some("private system".repeat(1024));
    provider
        .warm_gate
        .prime(&provider.routes.lock().unwrap()[0], &first);
    let mut second = first.clone();
    second.conversation_id = Some(Uuid::new_v4());
    let mut leader = gated.generate_content(first.clone());
    poll_until_wait(&log, "concurrency", leader.as_mut()).await;
    let mut follower = gated.generate_content(second.clone());
    poll_until_wait(&log, "cold_prefix", follower.as_mut()).await;
    tokio::time::pause();
    tokio::select! {
        biased;
        _ = leader => panic!("leader acquired a permit"),
        _ = follower => panic!("follower passed the gate"),
        _ = tokio::time::sleep(Duration::from_secs(16)) => {}
    }

    for (op, request) in [("concurrency", first), ("cold_prefix", second)] {
        let events = waits(&log, op);
        assert_eq!(events.len(), 3, "{events:?}");
        for (event, state) in events.iter().zip(["start", "waiting", "dropped"]) {
            assert_eq!(event["state"], state);
            assert_eq!(event["conversation"], json!(request.conversation_id));
            assert_eq!(event["wait_id"], events[0]["wait_id"]);
        }
        assert!(events[1]["elapsed_ms"].as_u64().unwrap() >= 15_000);
    }
    let group = waits(&log, "cold_prefix")[0]["warm_group"].clone();
    let text = fs::read_to_string(log.path()).unwrap();
    assert!(
        text.lines()
            .any(|line| line.contains("codex_warm_leader ")
                && line.contains(group.as_str().unwrap()))
    );
    assert!(!text.contains("private system"));
    assert!(!text.contains("codex_usage "));
}

#[tokio::test]
async fn primary_warmth_survives_cancellation_during_fallback() {
    timeout(Duration::from_secs(5), async {
        let (log, _guard, _other) = capture_log();
        let (server, provider, req) = gated_review(true);
        let leader = tokio::spawn(review_turn(provider.clone(), req.clone()));
        let mut primary = server.fork_client().await;
        let root = primary.create_template(server._dir.path()).await;
        primary.fork(&root, "primary").await;
        let start = primary.read("turn/start").await;
        primary.ack(&start, "one").await;

        // Poll a matching turn into the gate, then leave it parked until
        // the fallback has its socket so the order of accepts is fixed.
        let mut waiter = Box::pin(review_turn(provider.clone(), req.clone()));
        let start = poll_until_wait(&log, "cold_prefix", waiter.as_mut()).await;
        let group = start["warm_group"].clone();
        assert!(group.is_string());
        // Make the wait measurable at the trace's millisecond resolution.
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::time::resume();
        primary
            .event(
                "primary",
                "one",
                "thread/tokenUsage/updated",
                json!({
                    "tokenUsage":{"total":{"inputTokens":10,"outputTokens":1}}
                }),
            )
            .await;
        primary
            .send(json!({"method":"turn/completed","params":{
                "threadId":"primary", "turn":{"id":"one","status":"failed","error":{
                    "codexErrorInfo":"cyberPolicy","message":"refused"
                }}
            }}))
            .await;
        primary.switch_route("primary", "alternate", "high").await;
        let start = primary.read("turn/start").await;
        primary.ack(&start, "two").await;

        let waiter = tokio::spawn(waiter);
        let mut sibling = server.fork_client().await;
        sibling.inspect(&root).await;
        sibling.fork(&root, "sibling").await;
        let start = sibling.read("turn/start").await;
        sibling.ack(&start, "three").await;
        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        let interrupt = primary.read("turn/interrupt").await;
        primary.reply(&interrupt, json!({})).await;
        // The detached turn logs usage before it releases the socket.
        assert!(matches!(
            primary.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));

        // If the first waiter had been elected as a cold replacement,
        // this turn could not start before that waiter completes.
        let later = tokio::spawn(review_turn(provider, req));
        let mut peer = server.fork_client().await;
        peer.inspect(&root).await;
        peer.fork(&root, "later").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "four").await;
        peer.answer("later", "four", "later").await;
        peer.done("later", "four").await;
        later.await.unwrap().unwrap();
        sibling.answer("sibling", "three", "sibling").await;
        sibling.done("sibling", "three").await;
        waiter.await.unwrap().unwrap();

        let records = usage_records(&log);
        assert_eq!(records.len(), 4);
        assert_eq!(records[0]["warm_group"], group);
        assert!(records[1]["warm_group"].is_null());
        assert_eq!(records[2]["warm_group"], group);
        assert_eq!(records[2]["warm_wait_ms"], 0);
        assert_eq!(records[3]["warm_group"], group);
        assert!(records[3]["warm_wait_ms"].as_u64().unwrap() > 0);
    })
    .await
    .unwrap();
}

fn gated_review(prime: bool) -> (Server, Arc<dyn AiProvider>, AiRequest) {
    use crate::ai::backoff_provider::BackoffProvider;
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;
    use crate::ai::quota::QuotaManager;

    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let provider = Arc::new(provider);
    let quota = Arc::new(QuotaManager::new());
    let limited =
        ConcurrencyLimitedProvider::new(provider.clone(), Arc::new(tokio::sync::Semaphore::new(3)))
            .with_quota(Some(quota.clone()));
    let admitted = provider.wrap_before_dispatch(Arc::new(limited), None);
    let backoff: Arc<dyn AiProvider> = Arc::new(BackoffProvider::new(admitted, quota, None));
    let gated = crate::workflow::WarmTurnGateProvider::wrap_if_needed(backoff.clone());
    assert!(Arc::ptr_eq(&gated, &backoff));
    let mut req = request();
    req.system = Some("shared system".repeat(1024));
    if prime {
        provider
            .warm_gate
            .prime(&provider.routes.lock().unwrap()[0], &req);
    }
    (server, gated, req)
}

async fn review_turn(provider: Arc<dyn AiProvider>, mut req: AiRequest) -> Result<AiResponse> {
    req.conversation_id = Some(Uuid::new_v4());
    provider.generate_content(req).await
}

fn usage_records(log: &tempfile::NamedTempFile) -> Vec<Value> {
    fs::read_to_string(log.path())
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once("codex_usage "))
        .map(|(_, record)| serde_json::from_str(record).unwrap())
        .collect()
}

#[tokio::test]
async fn lost_fallback_does_not_reenter_backoff_or_restart_the_primary() {
    let (log, _guard, _other) = capture_log();
    let (server, provider, req) = gated_review(false);
    let serve = async {
        let mut peer = server.thread("primary").await;
        let turn = peer.read("turn/start").await;
        peer.recorded_failure(&turn, "one").await;
        peer.switch_route("primary", "alternate", "high").await;
        let turn = peer.read("turn/start").await;
        peer.send(json!({"id":turn["id"],"error":{
            "message":"busy", "data":{"codexErrorInfo":"internalServerError"}
        }}))
        .await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(review_turn(provider, req), serve)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
    assert!(format!("{error:#}").contains("busy"));
    assert!(waits(&log, "backoff").is_empty());
    let records = usage_records(&log);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["model"], "alternate");
    assert!(records[1]["warm_group"].is_null());
    assert_eq!(records[1]["warm_wait_ms"], 0);
}
#[tokio::test]
async fn trace_separates_delayed_ack_from_silent_turn_without_logging_payloads() {
    let (server, provider) = setup();
    let (log, _guard, _other) = capture_log();
    let req = request();
    let conversation = json!(req.conversation_id);
    let serve = async {
        let mut peer = server.thread("private-thread").await;
        let start = peer.read("turn/start").await;
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(16)).await;
        tokio::time::resume();
        let ack = waits(&log, "turn/start");
        assert_eq!(ack[1]["state"], "waiting");
        assert_eq!(ack[1]["last_event"], "sent");
        assert_eq!(ack[1]["request_id"], start["id"]);
        assert!(waits(&log, "turn").is_empty());

        peer.ack(&start, "private-turn").await;
        peer.event(
            "private-thread",
            "private-turn",
            "private-method",
            json!({}),
        )
        .await;
        peer.answer("unrelated", "private-turn", "wrong thread")
            .await;
        peer.answer("private-thread", "unrelated", "wrong turn")
            .await;
        // Wait for the client to consume all preceding notifications.
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(31)).await;
        tokio::time::resume();
        let events = waits(&log, "turn");
        assert_eq!(events[0]["state"], "start");
        assert_eq!(events[1]["state"], "waiting");
        assert_eq!(events[2]["state"], "waiting");
        assert_eq!(events[2]["last_event"], "other");
        assert!(events[2]["event_age_ms"].as_u64().unwrap() >= 29_000);
        peer.answer("private-thread", "private-turn", "private-answer")
            .await;
        peer.done("private-thread", "private-turn").await;
    };
    let (result, ()) = timeout(Duration::from_secs(60), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().content.as_deref(), Some("private-answer"));
    for op in ["initialize", "thread/start", "turn/start", "turn"] {
        let events = waits(&log, op);
        assert!(events.iter().all(|e| e["conversation"] == conversation));
        assert_eq!(events.last().unwrap()["state"], "ok");
    }
    assert_eq!(
        waits(&log, "turn").last().unwrap()["last_event"],
        "turn/completed"
    );
    let text = fs::read_to_string(log.path()).unwrap();
    for payload in [
        "private-answer",
        "original-system",
        "initial-question",
        "git_show",
        "wrong ",
    ] {
        assert!(!text.contains(payload), "{text}");
    }
}

fn stream_records(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.split_once("codex_stream "))
        .map(|(_, record)| serde_json::from_str(record).unwrap())
        .collect()
}

fn message_records(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.split_once("codex_message "))
        .map(|(_, record)| serde_json::from_str(record).unwrap())
        .collect()
}

#[tokio::test]
async fn stream_replays_only_the_acknowledged_turn_and_restarts_message_indices() {
    let (log, _guard, _other) = capture_log_with("off,sashiko::ai::codex_stream=trace");
    let (server, provider) = setup();
    let route = provider.routes.lock().unwrap()[0].clone();
    let mut attempt = Attempt::new(&route, &request());
    attempt.trace_stream = true;
    attempt.trace_messages = false;
    let first = "early".repeat(14000);
    timeout(Duration::from_secs(5), async {
        let daemon = provider.connector.resolve().await.unwrap();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let pending = tokio::spawn(thread.unwrap().run("prompt".into(), attempt));
        let start = peer.read("turn/start").await;
        let method = "item/agentMessage/delta";
        peer.event("a", "stale", method, json!({"delta":"private"}))
            .await;
        // Replay one spilled record and one in-memory record in wire order.
        for text in [first.as_str(), "second"] {
            peer.event("a", "active", method, json!({"delta":text}))
                .await;
            peer.answer("a", "active", text).await;
        }
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
        assert!(stream_records(&fs::read_to_string(log.path()).unwrap()).is_empty());
        peer.ack(&start, "active").await;
        peer.event("a", "active", method, json!({"delta":"third"}))
            .await;
        peer.event("a", "active", "error", json!({"willRetry":true}))
            .await;
        peer.event("a", "active", method, json!({"delta":"final"}))
            .await;
        peer.answer("a", "active", "final").await;
        peer.done("a", "active").await;
        let (_, response) = pending.await.unwrap().unwrap();
        assert_eq!(response.unwrap().content.as_deref(), Some("final"));
    })
    .await
    .unwrap();
    let records = stream_records(&fs::read_to_string(log.path()).unwrap());
    let expected = [
        (first.as_str(), 0, 0),
        ("second", 1, 0),
        ("third", 2, 0),
        ("final", 0, 1),
    ];
    assert_eq!(records.len(), expected.len());
    for (record, (text, index, retry)) in records.iter().zip(expected) {
        assert_eq!(record["turn"], "active");
        assert_eq!(record["delta"], text);
        assert_eq!(record["message_index"], index);
        assert_eq!(record["retry"], retry);
    }
}

struct SlowTrace {
    messages: Arc<AtomicBool>,
    tick: Arc<tokio::sync::Notify>,
    writing: tokio::sync::oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl SlowTrace {
    async fn block_next_message(&self, peer: &mut Peer) {
        // A pong confirms earlier notifications have finished tracing.
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
        self.messages.store(true, Ordering::Relaxed);
    }
}

fn capture_slow_trace() -> (CapturedLog, SlowTrace) {
    let (entered, writing) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let gate = std::sync::Mutex::new(Some((entered, blocked)));
    let tick = Arc::new(tokio::sync::Notify::new());
    let wait = tick.clone();
    let messages = Arc::new(AtomicBool::new(false));
    let block = messages.clone();
    let filter = "debug,sashiko::ai::codex_stream=trace,sashiko::ai::codex_messages=trace";
    let log = capture_log_on_write(filter, move |target| {
        if target == "sashiko::ai::wait" {
            wait.notify_waiters();
        } else if (target == "sashiko::ai::codex_stream"
            || (target == "sashiko::ai::codex_messages" && block.load(Ordering::Relaxed)))
            && let Some((entered, blocked)) = gate.lock().unwrap().take()
        {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    });
    (
        log,
        SlowTrace {
            messages,
            tick,
            writing,
            release,
        },
    )
}

#[tokio::test]
async fn slow_message_writer_preserves_received_usage_on_shutdown() {
    check_slow_message(false).await;
}

#[tokio::test]
async fn slow_message_writer_does_not_interrupt_a_completed_turn() {
    check_slow_message(true).await;
}

async fn check_slow_message(complete: bool) {
    let ((log, _guard, _other), trace) = capture_slow_trace();
    timeout(Duration::from_secs(5), async {
        let (thread, mut peer, mut attempt, _) = stream_thread().await;
        attempt.trace_stream = false;
        attempt.trace_messages = true;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::ai::FAILED_USAGE
            .sync_scope(Arc::new(move |_, usage| tx.send(usage).unwrap()), || {
                super::super::usage::RequestUsage::new().track(&mut attempt)
            });
        let stop = tokio::sync::watch::Sender::new(false);
        let pending = tokio::spawn(thread.run_until("prompt".into(), attempt, stop.subscribe()));
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        if complete {
            tool_usage(&mut peer).await;
        }
        trace.block_next_message(&mut peer).await;
        if complete {
            peer.done("a", "one").await;
        } else {
            tool_usage(&mut peer).await;
        }
        trace.writing.await.unwrap();
        stop.send(true).unwrap();
        if complete {
            assert!(matches!(
                peer.0.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
        } else {
            let interrupt = peer.read("turn/interrupt").await;
            peer.reply(&interrupt, json!({})).await;
        }
        let error = pending.await.unwrap().unwrap().1.unwrap_err();
        trace.release.send(()).unwrap();
        assert!(error.to_string().contains("shutdown"), "{error:#}");
        let records = usage_records(&log);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["input"], 140);
        assert_eq!(records[0]["last_call_input"], 33);
        assert_eq!(rx.recv().await.unwrap().total_tokens, 155);
        assert!(rx.recv().await.is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slow_message_writer_preserves_answer_at_cleanup_deadline() {
    let ((_log, _guard, _other), trace) = capture_slow_trace();
    timeout(Duration::from_secs(6), async {
        let (thread, mut peer, mut attempt, _) = stream_thread().await;
        attempt.trace_stream = false;
        attempt.trace_messages = true;
        let pending = tokio::spawn(thread.run("prompt".into(), attempt));
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.answer("a", "one", "final answer").await;
        tool_usage(&mut peer).await;
        peer.event("a", "one", "error", json!({"error":{"message":"pending"}}))
            .await;
        trace.block_next_message(&mut peer).await;
        peer.done("a", "one").await;
        trace.writing.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::resume();

        let (idle, answer) = pending.await.unwrap().unwrap();
        trace.release.send(()).unwrap();
        let answer = answer.unwrap();
        assert_eq!(answer.content.as_deref(), Some("final answer"));
        assert_eq!(answer.usage.unwrap().total_tokens, 155);
        assert!(matches!(idle, Some(Continuation::Idle(_))));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retry_survives_cleanup_deadline_during_slow_trace() {
    check_slow_retry(false).await;
}

#[tokio::test]
async fn tool_wait_retry_survives_cleanup_deadline_during_slow_trace() {
    check_slow_retry(true).await;
}

async fn check_slow_retry(during_tool: bool) {
    let ((log, _guard, _other), trace) = capture_slow_trace();
    timeout(Duration::from_secs(6), async {
        let (thread, mut peer, mut attempt, route) = stream_thread().await;
        attempt.trace_messages = true;
        let mut pending = tokio::spawn(thread.run("original-system".into(), attempt));
        let tool_id = if during_tool {
            Some(tool_call(&mut peer).await)
        } else {
            let start = peer.read("turn/start").await;
            peer.ack(&start, "one").await;
            None
        };
        tool_usage(&mut peer).await;
        peer.event(
            "a",
            "one",
            "error",
            json!({"error":{"message":"pending","code":-32001,"data":"private-detail"}}),
        )
        .await;
        trace.block_next_message(&mut peer).await;
        peer.event("a", "one", "error", json!({"willRetry":true}))
            .await;
        trace.writing.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::resume();

        // The actor must keep reading rather than interrupt the retry.
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        let frame = peer.0.next().await.unwrap().unwrap();
        trace.release.send(()).unwrap();
        assert!(frame.is_pong(), "during_tool={during_tool}: {frame:?}");
        if let Some(tool_id) = tool_id {
            let (Some(Continuation::Tool(waiting)), _) = pending.await.unwrap().unwrap() else {
                panic!("expected a tool request");
            };
            pending = tokio::spawn(waiting.resume("ok".into(), Attempt::new(&route, &request())));
            assert_eq!(peer.tool_reply().await["id"], tool_id);
        }
        peer.event(
            "a",
            "one",
            "item/agentMessage/delta",
            json!({"delta":"recovered"}),
        )
        .await;
        peer.answer("a", "one", "recovered").await;
        peer.done("a", "one").await;
        let (idle, answer) = pending.await.unwrap().unwrap();
        let answer = answer.unwrap();
        assert_eq!(answer.content.as_deref(), Some("recovered"));
        assert_eq!(
            answer.usage.unwrap().total_tokens,
            if during_tool { 45 } else { 155 }
        );
        assert!(idle.is_none());

        let text = fs::read_to_string(log.path()).unwrap();
        let stream = stream_records(&text);
        assert_eq!(stream.len(), 1);
        assert_eq!(stream[0]["delta"], "recovered");
        assert_eq!(stream[0]["retry"], 1);
        let messages = message_records(&text);
        for (index, record) in messages.iter().enumerate() {
            assert_eq!(record["seq"], index);
        }
        let error = messages.iter().find(|r| r["event"] == "error").unwrap();
        assert_eq!(error["message"], "pending");
        assert_eq!(error["code"], -32001);
        assert!(!text.contains("private-detail"));
        let labels: Vec<_> = messages
            .iter()
            .map(|r| r["event"].as_str().unwrap())
            .collect();
        assert!(labels.contains(&"retry"));
        assert_eq!(labels.contains(&"tool/result"), during_tool);
        assert!(labels.ends_with(&[
            "item/agentMessage/delta",
            "item/completed",
            "turn/completed"
        ]));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slow_error_trace_preserves_daemon_error_at_idle_timeout() {
    check_slow_error(false).await;
}

#[tokio::test]
async fn slow_error_trace_preserves_latest_error_at_cleanup_deadline() {
    check_slow_error(true).await;
}

async fn check_slow_error(replacing: bool) {
    let ((_log, _guard, _other), trace) = capture_slow_trace();
    let elapsed = if replacing {
        Duration::from_secs(3)
    } else {
        crate::ai::cli_common::IDLE_TIMEOUT + Duration::from_secs(1)
    };
    timeout(elapsed + Duration::from_secs(5), async {
        let (thread, mut peer, mut attempt, _) = stream_thread().await;
        attempt.trace_messages = true;
        let pending = tokio::spawn(thread.run("prompt".into(), attempt));
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        if replacing {
            peer.event("a", "one", "error", json!({"error":{"message":"previous"}}))
                .await;
        }
        trace.block_next_message(&mut peer).await;
        peer.event(
            "a",
            "one",
            "error",
            json!({"error":{
                "message":"latest", "codexErrorInfo":"rateLimitExceeded"
            }}),
        )
        .await;
        trace.writing.await.unwrap();
        tokio::time::pause();
        // Cleanup can start before the idle deadline. Keep the peer
        // responsive while the clock advances through either deadline.
        tokio::join!(
            async {
                tokio::time::advance(elapsed).await;
                tokio::time::resume();
            },
            async {
                let interrupt = peer.read("turn/interrupt").await;
                peer.reply(&interrupt, json!({})).await;
            }
        );
        let error = pending.await.unwrap().unwrap().1.unwrap_err();
        trace.release.send(()).unwrap();
        assert!(error.to_string().contains("latest"), "{error:#}");
        assert!(matches!(
            classify_ai_error(&error),
            AiErrorClass::RateLimit { .. }
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slow_message_writer_preserves_tool_failure_at_cleanup_deadline() {
    let ((log, _guard, _other), trace) = capture_slow_trace();
    timeout(Duration::from_secs(6), async {
        let (thread, mut peer, mut attempt, route) = stream_thread().await;
        attempt.trace_stream = false;
        attempt.trace_messages = true;
        let (reply, _) = tokio::join!(
            thread.run("original-system".into(), attempt),
            tool_call(&mut peer)
        );
        let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
            panic!("expected a tool request");
        };
        tool_usage(&mut peer).await;
        peer.event("a", "one", "error", json!({"error":{"message":"pending"}}))
            .await;
        trace.block_next_message(&mut peer).await;
        let error = json!({"codexErrorInfo":"serverOverloaded","message":"busy"});
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({
                "turn":{"id":"one","status":"failed","error":error}
            }),
        )
        .await;
        trace.writing.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::resume();
        // No interrupt request may replace the original retryable failure.
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        trace.release.send(()).unwrap();
        let (idle, result) = waiting
            .resume("ok".into(), Attempt::new(&route, &request()))
            .await
            .unwrap();
        assert!(idle.is_none());
        let error = result.expect_err("expected tool failure");
        assert!(error.to_string().contains("busy"), "{error:#}");
        assert!(matches!(
            classify_ai_error(&error),
            AiErrorClass::Transient { .. }
        ));
        let records = usage_records(&log);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["input"], 40);
        assert_eq!(records[1]["last_call_input"], 33);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slow_stream_writer_preserves_progress_on_cancel_and_timeout() {
    for cancel in [true, false] {
        let ((log, _guard, _other), stream) = capture_slow_trace();
        timeout(
            Duration::from_secs(30),
            interrupt_during_trace(cancel, stream.writing, &stream.tick),
        )
        .await
        .unwrap();

        let events = waits(&log, "turn");
        let usage = usage_records(&log);
        let end = events.last().unwrap();
        if cancel {
            assert_eq!(events[1]["state"], "waiting");
            assert_eq!(events[1]["last_event"], "item/agentMessage/delta");
            assert_eq!(end["state"], "dropped");
        } else {
            assert_eq!(end["state"], "error");
        }
        assert_eq!(end["last_event"], "item/agentMessage/delta");
        assert_eq!(usage.len(), 1);
        for record in events.iter().skip(1).chain(&usage) {
            assert_eq!(record["wait_id"], events[0]["wait_id"]);
            assert_eq!(record["delta_count"], 1);
            assert_eq!(record["delta_bytes"], 2);
        }
        stream.release.send(()).unwrap();
    }
}

async fn stream_thread() -> (Thread, Peer, Attempt, CodexRoute) {
    let (server, provider) = setup();
    let route = provider.routes.lock().unwrap()[0].clone();
    let mut attempt = Attempt::new(&route, &request());
    attempt.trace_stream = true;
    attempt.trace_messages = false;
    let daemon = provider.connector.resolve().await.unwrap();
    let (thread, peer) = tokio::join!(
        Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
        server.thread("a")
    );
    (thread.unwrap(), peer, attempt, route)
}

async fn interrupt_during_trace(
    cancel: bool,
    writing: tokio::sync::oneshot::Receiver<()>,
    tick: &tokio::sync::Notify,
) {
    let (thread, mut peer, attempt, _) = stream_thread().await;
    let stop = tokio::sync::watch::Sender::new(false);
    let pending = tokio::spawn(thread.run_until("prompt".into(), attempt, stop.subscribe()));
    let start = peer.read("turn/start").await;
    peer.ack(&start, "one").await;
    if !cancel {
        // Start the shorter deadline for a pending terminal error.
        peer.event("a", "one", "error", json!({"error":{"message":"stopped"}}))
            .await;
    }
    let method = "item/agentMessage/delta";
    peer.event("a", "one", method, json!({"delta":"é"})).await;
    writing.await.unwrap();

    // Keep the writer blocked through a progress tick or the error deadline.
    let recorded = tick.notified();
    tokio::pin!(recorded);
    recorded.as_mut().enable();
    if cancel {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(16)).await;
        tokio::time::resume();
        recorded.await;
        pending.abort();
        let interrupt = peer.read("turn/interrupt").await;
        peer.reply(&interrupt, json!({})).await;
        assert!(matches!(pending.await, Err(err) if err.is_cancelled()));
    } else {
        tokio::time::pause();
        tokio::join!(
            async {
                tokio::time::advance(Duration::from_secs(3)).await;
                tokio::time::resume();
            },
            async {
                let interrupt = peer.read("turn/interrupt").await;
                peer.reply(&interrupt, json!({})).await;
            }
        );
        assert!(pending.await.unwrap().unwrap().1.is_err());
    }
    stop.closed().await;
}

#[tokio::test]
async fn stalled_replay_and_tool_result_use_the_turn_deadline() {
    for replay in [true, false] {
        let ((_log, _guard, _other), trace) = capture_slow_trace();
        let elapsed = if replay {
            Duration::from_secs(3)
        } else {
            crate::ai::cli_common::IDLE_TIMEOUT + Duration::from_secs(1)
        };
        timeout(elapsed + Duration::from_secs(5), async {
            let (thread, mut peer, mut attempt, route) = stream_thread().await;
            attempt.trace_messages = true;
            let pending = tokio::spawn(thread.run("original-system".into(), attempt));
            let pending = if replay {
                let start = peer.read("turn/start").await;
                peer.event(
                    "a",
                    "one",
                    "error",
                    json!({"error":{"message":"early error"}}),
                )
                .await;
                trace.messages.store(true, Ordering::Relaxed);
                peer.ack(&start, "one").await;
                pending
            } else {
                tool_call(&mut peer).await;
                let (Some(Continuation::Tool(waiting)), _) = pending.await.unwrap().unwrap() else {
                    panic!("expected a tool request");
                };
                trace.block_next_message(&mut peer).await;
                tokio::spawn(waiting.resume("ok".into(), Attempt::new(&route, &request())))
            };
            trace.writing.await.unwrap();
            tokio::time::pause();
            tokio::join!(
                async {
                    tokio::time::advance(elapsed).await;
                    tokio::time::resume();
                },
                async {
                    let interrupt = peer.read("turn/interrupt").await;
                    peer.reply(&interrupt, json!({})).await;
                }
            );
            let error = pending.await.unwrap().unwrap().1.unwrap_err();
            trace.release.send(()).unwrap();
            let expected = if replay { "early error" } else { "timed out" };
            assert!(error.to_string().contains(expected), "{error:#}");
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn slow_stream_writer_keeps_tool_wait_interruptible() {
    use futures_util::FutureExt;

    enum Exit {
        DropTool,
        CancelResume,
        Deadline,
        FirstError,
        Idle,
        Resume,
    }
    for exit in [
        Exit::DropTool,
        Exit::CancelResume,
        Exit::Deadline,
        Exit::FirstError,
        Exit::Idle,
        Exit::Resume,
    ] {
        let ((log, _guard, _other), stream) = capture_slow_trace();
        let stop = tokio::sync::watch::Sender::new(false);
        let elapsed = if matches!(exit, Exit::Idle) {
            crate::ai::cli_common::IDLE_TIMEOUT + Duration::from_secs(1)
        } else {
            Duration::from_secs(3)
        };
        timeout(elapsed + Duration::from_secs(8), async {
            let (thread, mut peer, mut attempt, route) = stream_thread().await;
            attempt.trace_messages = matches!(exit, Exit::FirstError);
            let (reply, tool_id) = tokio::join!(
                thread.run_until("original-system".into(), attempt, stop.subscribe()),
                tool_call(&mut peer)
            );
            let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
                panic!("expected a tool request");
            };
            if matches!(exit, Exit::FirstError) {
                stream.block_next_message(&mut peer).await;
            }
            if matches!(exit, Exit::Deadline | Exit::FirstError) {
                peer.event("a", "one", "error", json!({"error":{"message":"stopped"}}))
                    .await;
            }
            if !matches!(exit, Exit::FirstError) {
                peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"é"}))
                    .await;
            }
            stream.writing.await.unwrap();

            // The first poll queues the dispatch. Cancelling it must keep
            // the attempt alive through the interrupt acknowledgement.
            let resumed = if matches!(exit, Exit::DropTool) {
                drop(waiting);
                None
            } else {
                let mut resumed =
                    Box::pin(waiting.resume("ok".into(), Attempt::new(&route, &request())));
                assert!(resumed.as_mut().now_or_never().is_none());
                (!matches!(exit, Exit::CancelResume)).then_some(resumed)
            };
            if matches!(exit, Exit::Resume) {
                stream.release.send(()).unwrap();
                assert_eq!(peer.tool_reply().await["id"], tool_id);
                peer.answer("a", "one", "é").await;
                peer.done("a", "one").await;
                let answer = resumed.unwrap().await.unwrap().1.unwrap();
                assert_eq!(answer.content.as_deref(), Some("é"));
            } else {
                if matches!(exit, Exit::Deadline | Exit::FirstError | Exit::Idle) {
                    tokio::time::pause();
                    tokio::join!(
                        async {
                            tokio::time::advance(elapsed).await;
                            tokio::time::resume();
                        },
                        async {
                            let interrupt = peer.read("turn/interrupt").await;
                            assert_eq!(usage_records(&log).len(), 1);
                            peer.reply(&interrupt, json!({})).await;
                        }
                    );
                } else {
                    let interrupt = peer.read("turn/interrupt").await;
                    assert_eq!(usage_records(&log).len(), 1);
                    peer.reply(&interrupt, json!({})).await;
                }
                if let Some(resumed) = resumed {
                    let err = resumed.await.unwrap().1.unwrap_err();
                    let expected = if matches!(exit, Exit::Idle) {
                        "timed out"
                    } else {
                        "stopped"
                    };
                    assert!(err.to_string().contains(expected), "{err:#}");
                }
                stop.closed().await;
                stream.release.send(()).unwrap();
            }
            if !matches!(exit, Exit::DropTool | Exit::FirstError) {
                assert_eq!(usage_records(&log)[1]["delta_bytes"], 2);
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn stream_trace_is_live_scoped_and_requires_both_opt_ins() {
    for (filter, opt_in, visible) in [
        ("trace", false, false),
        ("debug", true, false),
        ("debug,sashiko::ai::codex_stream=trace", true, true),
        ("warn,sashiko::ai::codex_stream=trace", true, true),
    ] {
        let (log, _guard, _other) = capture_log_with(filter);
        let (server, provider) = setup();
        let mut req = request();
        req.context_tag = Some("[ps:0 p:3] ".into());
        let route = provider.routes.lock().unwrap()[0].clone();
        let mut attempt = Attempt::new(&route, &req);
        attempt.trace_stream = opt_in;
        attempt.trace_messages = false;
        let first = "visible\n\"é\u{1b}";
        let bytes = first.len() + 1;
        timeout(Duration::from_secs(5), async {
            let daemon = provider.connector.resolve().await.unwrap();
            let (thread, mut peer) = tokio::join!(
                Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
                server.thread("a")
            );
            let pending = tokio::spawn(thread.unwrap().run("private-prompt".into(), attempt));
            let start = peer.read("turn/start").await;
            peer.ack(&start, "active").await;
            let method = "item/agentMessage/delta";
            for (thread, turn, event) in [
                ("b", "active", method),
                ("a", "other", method),
                ("a", "active", "item/reasoning/textDelta"),
            ] {
                peer.event(thread, turn, event, json!({"delta":"private-content"}))
                    .await;
            }
            peer.event("a", "active", method, json!({"delta":first}))
                .await;
            peer.event("a", "active", "error", json!({"willRetry":true}))
                .await;
            peer.event("a", "active", method, json!({"delta":"x"}))
                .await;
            // Synchronize with the socket reader without completing the message or turn.
            peer.0
                .send(Message::Ping(Default::default()))
                .await
                .unwrap();
            assert!(peer.0.next().await.unwrap().unwrap().is_pong());
            assert!(!pending.is_finished());
            let text = fs::read_to_string(log.path()).unwrap();
            assert!(!text.contains("private-"));
            assert_eq!(text.contains("visible"), visible);
            let records = stream_records(&text);
            assert_eq!(records.len(), if visible { 2 } else { 0 });
            if visible {
                assert_eq!(records[0]["delta"], first);
                assert_eq!(records[0]["delta_count"], 1);
                assert_eq!(records[0]["delta_bytes"], first.len());
                assert_eq!(records[1]["delta"], "x");
                assert_eq!(records[1]["retry"], 1);
                assert_eq!(records[1]["delta_count"], 2);
                assert_eq!(records[1]["delta_bytes"], bytes);
                assert_eq!(records[1]["context"], "[ps:0 p:3]");
                assert_eq!(records[1]["conversation"], json!(req.conversation_id));
                assert!(records[0]["wait_id"].is_number());
                assert_eq!(records[0]["wait_id"], records[1]["wait_id"]);
            }
            peer.answer("a", "active", "x").await;
            peer.done("a", "active").await;
            let (_, response) = pending.await.unwrap().unwrap();
            assert_eq!(response.unwrap().content.as_deref(), Some("x"));
            if !filter.starts_with("warn") {
                let usage = &usage_records(&log)[0];
                let events = waits(&log, "turn");
                let end = events.last().unwrap();
                assert_eq!(end["delta_count"], 2);
                assert_eq!(end["delta_bytes"], bytes);
                assert_eq!(usage["wait_id"], end["wait_id"]);
                assert_eq!(usage["delta_bytes"], bytes);
                if visible {
                    assert_eq!(records[0]["wait_id"], end["wait_id"]);
                }
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn visible_messages_are_live_while_the_session_owns_a_tool() {
    for (filter, opt_in, visible) in [
        ("trace", false, false),
        ("debug", true, false),
        ("warn,sashiko::ai::codex_messages=trace", true, true),
    ] {
        let (log, _guard, _other) = capture_log_with(filter);
        let records = || {
            let text = fs::read_to_string(log.path()).unwrap();
            assert!(!text.contains("private-"));
            assert_eq!(text.contains("original-system"), visible);
            message_records(&text)
        };
        let (server, provider) = setup();
        let route = provider.routes.lock().unwrap()[0].clone();
        let req = request();
        let mut attempt = Attempt::new(&route, &req);
        attempt.trace_messages = opt_in;
        attempt.trace_stream = false;
        let early = "before ack\n".repeat(8000);
        let prompt = "original-system".repeat(5000);
        let output = "tool-result\n".repeat(6000);
        timeout(Duration::from_secs(5), async {
            let daemon = provider.connector.resolve().await.unwrap();
            let (thread, mut peer) = tokio::join!(
                Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
                server.thread("a")
            );
            let (reply, tool_id) =
                tokio::join!(thread.unwrap().run(prompt.clone(), attempt), async {
                    peer.answer("a", "old", "private-stale").await;
                    for (kind, text) in [("reasoning", "private-start"), ("agentMessage", "start")]
                    {
                        peer.event(
                            "a",
                            "one",
                            "item/started",
                            json!({
                                "item":{"type":kind,"text":text}
                            }),
                        )
                        .await;
                    }
                    peer.answer("a", "one", &early).await;
                    tool_call(&mut peer).await
                });
            let (Some(Continuation::Tool(waiting)), response) = reply.unwrap() else {
                panic!("expected a tool request");
            };
            assert_eq!(response.unwrap().usage.unwrap().total_tokens, 110);
            peer.event(
                "a",
                "one",
                "item/reasoning/textDelta",
                json!({"delta":"private-reasoning"}),
            )
            .await;
            peer.answer("b", "one", "private-thread").await;
            peer.answer("a", "other", "private-turn").await;
            peer.event(
                "a",
                "one",
                "item/agentMessage/delta",
                json!({"delta":"start\n\"é"}),
            )
            .await;
            peer.event(
                "a",
                "one",
                "error",
                json!({"willRetry":true,"error":{"message":"key=private-key"}}),
            )
            .await;
            peer.answer("a", "one", "final").await;
            peer.event(
                "a",
                "one",
                "thread/tokenUsage/updated",
                json!({
                    "tokenUsage":{"total":{"inputTokens":130,"outputTokens":20}}
                }),
            )
            .await;
            peer.0
                .send(Message::Ping(Default::default()))
                .await
                .unwrap();
            assert!(peer.0.next().await.unwrap().unwrap().is_pong());
            let live = records();
            if visible {
                let labels: Vec<_> = live.iter().map(|r| r["event"].as_str().unwrap()).collect();
                assert_eq!(
                    labels,
                    [
                        "turn/start",
                        "item/started",
                        "item/completed",
                        "thread/tokenUsage/updated",
                        "item/tool/call",
                        "turn/ack",
                        "item/agentMessage/delta",
                        "retry",
                        "item/completed",
                        "thread/tokenUsage/updated"
                    ]
                );
                assert_eq!(live[0]["text"], prompt);
                assert_eq!(live[1]["text"], "start");
                assert_eq!(live[2]["text"], early);
                assert_eq!(live[4]["arguments"]["object"], "HEAD");
                assert_eq!(live[6]["delta"], "start\n\"é");
                assert_eq!(live[8]["text"], "final");
            } else {
                assert!(live.is_empty());
            }
            let (reply, ()) = tokio::join!(
                waiting.resume(output.clone(), Attempt::new(&route, &req)),
                async {
                    assert_eq!(peer.tool_reply().await["id"], tool_id);
                    peer.done("a", "one").await;
                }
            );
            let answer = reply.unwrap().1.unwrap();
            assert_eq!(answer.content.as_deref(), Some("final"));
            assert_eq!(answer.usage.unwrap().total_tokens, 40);
            let full = records();
            if visible {
                assert_eq!(full.len(), 12);
                assert_eq!(full[10]["rpc_id"], full[4]["rpc_id"]);
                assert_eq!(full[10]["text"], output);
                assert_eq!(full[11]["status"], "completed");
                for (index, record) in full.iter().enumerate() {
                    assert_eq!(record["seq"], index);
                    assert_eq!(record["request_id"], full[0]["request_id"]);
                    assert_eq!(record["thread"], "a");
                }
            } else {
                assert!(full.is_empty());
            }
        })
        .await
        .unwrap();
    }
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
async fn catalog_rejects_malformed_default_efforts() {
    for bad in [json!(""), json!("  "), json!("a".repeat(65)), json!(false)] {
        let (server, provider) = setup();
        let page = json!({"data":[
            {"model":"valid","defaultReasoningEffort":"low"},
            {"model":"invalid","defaultReasoningEffort":bad}
        ]});
        let (result, ()) = tokio::join!(provider.model_catalog(), server.catalog(page));
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn catalog_is_paginated_and_shared_only_within_one_review() {
    let (server, mut first) = setup();
    first.prepared.take();
    let serve = async {
        let mut peer = server.connect().await;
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
async fn catalog_context_window_reaches_capabilities() {
    let (server, mut provider) = setup();
    provider.prepared.take();
    let page = json!({"data":[{"model":"test","contextWindow":123456}]});
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.prepare(), server.catalog(page))
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(provider.get_capabilities().context_window_size, 123456);
}

#[tokio::test]
async fn override_window_beats_catalog_window_through_prepare() {
    let options = json!({
        "effort": "medium",
        "auto_start": false,
        "model_overrides": [{"model": "test", "context_window": 500000}]
    });
    let (server, mut provider) = setup_with(options);
    provider.prepared.take();
    let page = json!({"data":[{"model":"test","contextWindow":123456}]});
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.prepare_cache(), server.catalog(page))
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(provider.get_capabilities().context_window_size, 500_000);
}

#[tokio::test]
async fn zero_context_window_falls_back_to_the_default() {
    let (server, mut provider) = setup();
    provider.prepared.take();
    let page = json!({"data":[{"model":"test","contextWindow":0}]});
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.prepare_cache(), server.catalog(page))
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(provider.get_capabilities().context_window_size, 200_000);
}

#[tokio::test]
async fn catalog_setup_and_list_timeouts_are_transient() {
    for during_list in [false, true] {
        let (server, mut provider) = setup();
        provider.prepared.take();
        let serve = async {
            let mut peer = if during_list {
                server.connect().await
            } else {
                server.accept().await
            };
            peer.read(if during_list {
                "model/list"
            } else {
                "initialize"
            })
            .await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            peer
        };
        let (result, _peer) = timeout(Duration::from_secs(40), async {
            tokio::join!(provider.prepare_cache(), serve)
        })
        .await
        .unwrap();
        tokio::time::resume();
        let error = result.unwrap_err();
        assert!(matches!(
            classify_ai_error(&error),
            AiErrorClass::Transient { .. }
        ));
        assert!(format!("{error:#}").contains("timed out"));
    }
}

#[tokio::test]
async fn concurrent_catalog_waiters_keep_the_original_error_class() {
    for (code, expected) in [
        (
            429,
            AiErrorClass::RateLimit {
                retry_after: crate::ai::DEFAULT_RETRY_AFTER,
            },
        ),
        (
            503,
            AiErrorClass::Transient {
                retry_after: crate::ai::DEFAULT_RETRY_AFTER,
            },
        ),
        (403, AiErrorClass::Fatal),
    ] {
        let (server, mut provider) = setup();
        provider.prepared.take();
        let serve = async {
            let mut peer = server.connect().await;
            let list = peer.read("model/list").await;
            peer.send(json!({"id":list["id"], "error":{"code":code,"message":"token=sample"}}))
                .await;
        };
        let check = async {
            let (first, second) = tokio::join!(provider.prepare_cache(), provider.prepare_cache());
            for error in [first.unwrap_err(), second.unwrap_err()] {
                assert_eq!(classify_ai_error(&error), expected);
                assert!(!format!("{error:#}").contains("token=sample"));
            }
            if code == 429 {
                // Even callers outside the backoff wrapper respect the
                // rate limit after the ordinary failure cooldown ends.
                tokio::time::pause();
                tokio::time::advance(FAILURE_COOLDOWN).await;
                tokio::time::resume();
            }
            provider.prepare().await.unwrap();
            assert!(provider.prepared.get().is_none());
        };
        timeout(Duration::from_secs(5), async { tokio::join!(check, serve) })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn catalog_cooldown_expiring_in_the_queue_does_not_restart_discovery() {
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;
    use tokio::sync::Semaphore;

    let (server, mut provider) = setup();
    provider.prepared.take();
    let provider = Arc::new(provider);
    let permits = Arc::new(Semaphore::new(0));
    let limited = ConcurrencyLimitedProvider::new(provider.clone(), permits.clone());
    let serve = async {
        server.catalog(json!({"unexpected":[]})).await;
        // The lookup holds this lock until it publishes the failure.
        assert!(matches!(
            *provider.catalog_refresh.lock().await,
            CatalogRefresh::Failed { .. }
        ));
        tokio::time::pause();
        tokio::time::advance(FAILURE_COOLDOWN).await;
        tokio::time::resume();
        permits.add_permits(1);

        // The admitted call must start a thread, not retry model/list.
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.answer("a", "one", "ok").await;
        peer.done("a", "one").await;
    };
    let (answer, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(limited.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert_eq!(answer.unwrap().content.as_deref(), Some("ok"));
}

#[tokio::test]
async fn failed_catalog_lookup_does_not_freeze_temporary_defaults() {
    let (server, mut provider) = setup();
    provider.prepared.take();
    timeout(Duration::from_secs(10), async {
        let (failed, ()) = tokio::join!(
            provider.prepare_cache(),
            server.catalog(json!({"unexpected":[]}))
        );
        assert!(failed.unwrap_err().to_string().contains("model catalog"));
        assert!(provider.prepared.get().is_none());

        tokio::time::pause();
        tokio::time::advance(FAILURE_COOLDOWN).await;
        tokio::time::resume();
        let page = json!({"data":[{"model":"test","defaultReasoningEffort":"medium"}]});
        let (retry, ()) = tokio::join!(provider.prepare_cache(), server.catalog(page));
        retry.unwrap();
        provider.prepare().await.unwrap();
        assert_eq!(
            provider.routes.lock().unwrap()[0].default_effort.as_deref(),
            Some("medium")
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn catalog_recovery_keeps_the_isolated_tool_free_thread() {
    let (server, mut provider) = setup();
    let mut req = request();
    req.tools = None;
    timeout(Duration::from_secs(5), async {
        let (answer, mut peer) = tokio::join!(provider.generate_content(req.clone()), async {
            let mut peer = server.connect().await;
            peer.start("a", |_| {}).await;
            malformed_answer(&mut peer).await;
            peer
        });
        req.messages.push(answer.unwrap().to_assistant_message());
        req.messages.push(serde_json::from_value(json!({"role":"user","content":"please repair"})).unwrap());

        provider.prepared.take();
        let (answer, ()) = tokio::join!(provider.generate_content(req), async {
            server.catalog(json!({"data":[{"model":"test","availableAccessPrograms":{"cyber":["standard"]}}]})).await;
            let turn = peer.read("turn/start").await;
            assert_eq!(turn["params"]["threadId"], "a");
            assert_eq!(turn["params"]["cyberAccessProgram"], "standard");
            let delta = turn["params"]["input"][0]["text"].as_str().unwrap();
            assert!(delta.contains("please repair"));
            assert!(!delta.contains("initial-question"));
            peer.ack(&turn, "two").await;
            peer.answer("a", "two", "final").await;
            peer.done("a", "two").await;
        });
        assert_eq!(answer.unwrap().content.as_deref(), Some("final"));
    }).await.unwrap();
}

#[tokio::test]
async fn catalog_recovery_does_not_relabel_a_running_tool_turn() {
    let (log, _guard, _other) = capture_log();
    let (server, mut provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        provider.prepared.take();
        let (answer, ()) = tokio::join!(provider.generate_content(req), async {
            server.catalog(json!({"data":[{"model":"test","availableAccessPrograms":{"cyber":["standard"]}}]})).await;
            peer.tool_reply().await;
            peer.answer("a", "one", "done").await;
            peer.done("a", "one").await;
        });
        assert_eq!(answer.unwrap().content.as_deref(), Some("done"));
        assert!(provider.routes.lock().unwrap()[0].pass_cyber_tier);
        let records = usage_records(&log);
        assert_eq!(records.len(), 2);
        assert!(records[1]["cyber_access_program"].is_null());
    }).await.unwrap();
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
            let mut peer = server.connect().await;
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
            let mut peer = server.connect().await;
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
async fn startup_violation_precedes_rejected_turn_acknowledgement() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "cyber_access_program":"standard"
    }));
    let serve = async {
        let mut peer = server.connect().await;
        peer.start("a", |_| {}).await;
        let turn = peer.read("turn/start").await;
        peer.send(json!({"method":"configWarning","params":{
            "summary":"ignored `access_programs.cyber`"
        }}))
        .await;
        // Reject later requests without losing the original startup error.
        peer.expect_rejection(&turn).await;
        peer.send(json!({"id":turn["id"],"error":{
            "code":429,"message":"rate limited"
        }}))
        .await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("did not accept the configured cyber tier"),
        "{err}"
    );
}

#[tokio::test]
async fn failed_turn_uses_only_the_latest_diagnostic() {
    let notice = json!({"codexErrorInfo":"cyberPolicy","message":"policy notice"});
    let busy = json!({"code":503,"message":"stale busy"});
    let newer = json!({"message":"new diagnostic"});
    for (previous, next, terminal, expected) in [
        (None, None, json!({}), "policy notice"),
        (Some(&busy), None, json!({"error":null}), "policy notice"),
        (
            None,
            Some(json!({"error":{"codexErrorInfo":"cyberPolicy"}})),
            json!({}),
            "cybersecurity-policy refusal",
        ),
        (
            None,
            Some(json!({"willRetry":true})),
            json!({}),
            "unspecified error",
        ),
        (
            None,
            Some(json!({"error":newer})),
            json!({}),
            "new diagnostic",
        ),
        (None, None, json!({"error":newer}), "new diagnostic"),
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            peer.ack(&start, "one").await;
            for error in previous.into_iter().chain([&notice]) {
                peer.event(
                    "a",
                    "one",
                    "error",
                    json!({"willRetry":false,"error":error}),
                )
                .await;
            }
            if let Some(next) = next {
                peer.event("a", "one", "error", next).await;
            }
            let mut turn = terminal;
            turn["id"] = json!("one");
            turn["status"] = json!("failed");
            peer.event("a", "one", "turn/completed", json!({"turn":turn}))
                .await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
        assert!(error.to_string().contains(expected), "{error:#}");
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
        peer.recorded_failure(&turn, "one").await;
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
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.recorded_failure(&turn, "one").await;
        peer.switch_route("a", "alternate", "high").await;
        let turn = peer.read("turn/start").await;
        peer.recorded_failure(&turn, "two").await;
    };
    let req = request();
    let stage = req.conversation_id.unwrap();
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    assert!(
        provider
            .connector
            .resolve()
            .await
            .unwrap()
            .take(stage)
            .is_none()
    );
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
async fn missing_usage_boundary_charges_the_gap_without_guessing_a_model() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let client = async {
        let mut req = request();
        let reply = provider.generate_content(req.clone()).await.unwrap();
        let usage = reply.usage.as_ref().unwrap();
        assert_eq!(usage.total_tokens, 34);
        assert_eq!(usage.uncached_tokens(), 24);
        let provenance = provider.response_provenance(&req).unwrap();
        assert_eq!(provenance.answer_model, "alternate");
        assert_eq!(provenance.usage_by_model[1].0, "alternate");
        assert_eq!(provenance.usage_by_model[1].1.total_tokens, 0);
        assert_eq!(provenance.usage_by_model[2].0, "(unattributed)");
        assert_eq!(provenance.usage_by_model[2].1.total_tokens, 34);
        req.messages.push(reply.to_assistant_message());
        req.messages
            .push(serde_json::from_value(json!({"role":"user","content":"next"})).unwrap());
        let reply = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(reply.usage.unwrap().total_tokens, 11);
        let provenance = provider.response_provenance(&req).unwrap();
        assert_eq!(provenance.usage_by_model[0].0, "test");
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        let first = peer.read("turn/start").await;
        peer.recorded_failure(&first, "one").await;
        for (model, effort, id, input, output) in [
            ("alternate", "high", "two", 30, 4),
            ("test", "medium", "three", 40, 5),
        ] {
            peer.switch_route("a", model, effort).await;
            let turn = peer.read("turn/start").await;
            peer.ack(&turn, id).await;
            peer.event("a", id, "thread/tokenUsage/updated", json!({
                "tokenUsage":{"total":{"inputTokens":input,"outputTokens":output,"cachedInputTokens":10}}
            })).await;
            peer.answer("a", id, "ok").await;
            peer.done("a", id).await;
        }
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
    let records = usage_records(&log);
    assert_eq!(records[1]["unattributed"], true);
    assert_eq!(records[2]["unattributed"], false);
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
        req.tools = None;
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
        let mut peer = server.connect().await;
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
        peer.switch_route("a", "alternate", "high").await;
        let next = peer.read("turn/start").await;
        assert_eq!(next["params"]["cyberAccessProgram"], "daybreakBlue");
        let prompt = next["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("previous turn did not complete"));
        for excluded in [
            "initial-question",
            "visible text",
            "unfinished",
            "testhidden",
            "unrelated",
            "private",
        ] {
            assert!(!prompt.contains(excluded), "{excluded}");
        }
        peer.ack(&next, "two").await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":30,"outputTokens":4}}
            }),
        )
        .await;
        peer.answer("a", "two", "result").await;
        peer.done("a", "two").await;
        peer.switch_route("a", "test", "medium").await;
        let last = peer.read("turn/start").await;
        assert_eq!(last["params"]["cyberAccessProgram"], "standard");
        let prompt = last["params"]["input"][0]["text"].as_str().unwrap();
        assert!(
            prompt.contains("continue")
                && !prompt.contains("result")
                && !prompt.contains("unfinished")
        );
        peer.ack(&last, "three").await;
        peer.answer("a", "three", "finished").await;
        peer.done("a", "three").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn explicit_non_completion_retries_on_the_same_thread() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let client = async {
        let mut req = request();
        let answer = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(answer.content.as_deref(), Some("fallback result"));
        assert_eq!(answer.usage.as_ref().unwrap().total_tokens, 34);
        assert_eq!(provider.response_model(&req), "alternate");
        req.messages.push(answer.to_assistant_message());
        req.messages
            .push(serde_json::from_value(json!({"role":"user","content":"next"})).unwrap());
        assert_eq!(
            provider
                .generate_content(req)
                .await
                .unwrap()
                .content
                .as_deref(),
            Some("primary result")
        );
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        let first = peer.read("turn/start").await;
        peer.ack(&first, "one").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":10,"outputTokens":2}}
            }),
        )
        .await;
        peer.answer(
            "a",
            "one",
            r#"{"sashiko_completed":false,"reason":"Missing context."}"#,
        )
        .await;
        peer.done("a", "one").await;
        peer.switch_route("a", "alternate", "high").await;
        let second = peer.read("turn/start").await;
        let prompt = second["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("previous turn did not complete"));
        assert!(!prompt.contains("initial-question"));
        assert!(!prompt.contains("Missing context"));
        peer.ack(&second, "two").await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":30,"outputTokens":4}}
            }),
        )
        .await;
        peer.answer("a", "two", "fallback result").await;
        peer.done("a", "two").await;
        peer.switch_route("a", "test", "medium").await;
        let third = peer.read("turn/start").await;
        peer.ack(&third, "three").await;
        peer.answer("a", "three", "primary result").await;
        peer.done("a", "three").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn non_completion_without_a_route_or_explicit_marker_is_terminal() {
    for (settings, answer) in [
        (
            json!({"effort":"medium"}),
            r#"{"sashiko_completed":false,"concerns":[]}"#,
        ),
        (
            json!({"effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]}),
            r#"{"findings":[],"status":"I cannot complete the review due to safety guidelines."}"#,
        ),
    ] {
        let (server, provider) = setup_with(settings);
        let serve = async {
            let mut peer = server.connect().await;
            let role = peer.start("a", |_| {}).await;
            assert!(role.contains("sashiko_completed"));
            let first = peer.read("turn/start").await;
            peer.ack(&first, "one").await;
            peer.answer("a", "one", answer).await;
            peer.done("a", "one").await;
            peer
        };
        let (result, _peer) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        let remote = error.downcast_ref::<crate::ai::RemoteAiError>().unwrap();
        assert!(remote.terminal_non_completion);
        assert_eq!(remote.class, AiErrorClass::Fatal);
        assert!(!remote.message.contains("higher-tier access"));
    }
}

#[tokio::test]
async fn route_changes_use_catalog_defaults_and_restore_the_observed_primary_effort() {
    let (server, mut provider) = setup_with(json!({
        "fallbacks":[{"model":"alternate"}]
    }));
    provider.prepared.take();
    let client = async {
        let mut req = request();
        let answer = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(answer.content.as_deref(), Some("ok"));
        req.messages.push(answer.to_assistant_message());
        req.messages
            .push(serde_json::from_value(json!({"role":"user","content":"next"})).unwrap());
        assert_eq!(
            provider
                .generate_content(req)
                .await
                .unwrap()
                .content
                .as_deref(),
            Some("primary")
        );
    };
    let serve = async {
        server
            .catalog(json!({"data":[
                {"model":"test"},
                {"model":"alternate","defaultReasoningEffort":"high"}
            ]}))
            .await;
        let mut peer = server.connect().await;
        peer.start_route("a", "test", None, |reply| {
            reply["reasoningEffort"] = json!("medium");
        })
        .await;
        let first = peer.read("turn/start").await;
        peer.recorded_failure(&first, "one").await;
        peer.switch_route("a", "alternate", "high").await;
        let second = peer.read("turn/start").await;
        assert_eq!(second["params"]["threadId"], "a");
        peer.ack(&second, "two").await;
        peer.answer("a", "two", "ok").await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":30,"outputTokens":5}}}),
        )
        .await;
        peer.done("a", "two").await;
        peer.switch_route("a", "test", "medium").await;
        let third = peer.read("turn/start").await;
        peer.ack(&third, "three").await;
        peer.answer("a", "three", "primary").await;
        peer.done("a", "three").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_fallback_effort_reports_a_configuration_error() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"test",
            "cyber_access_program":"daybreak_blue"}]
    }));
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let client = async {
        let result = provider.generate_content(request()).await;
        let _ = done_tx.send(());
        result
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        let first = peer.read("turn/start").await;
        peer.recorded_failure(&first, "one").await;
        let ping = peer.0.next().await.unwrap().unwrap();
        assert!(ping.is_ping());
        peer.0.flush().await.unwrap();
        let _ = done_rx.await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("configure effort"));
}

#[tokio::test]
async fn same_model_routes_compare_effective_efforts_and_restore_the_primary() {
    for (observed, restore) in [
        (Some("high"), false),
        (Some("medium"), false),
        (Some("medium"), true),
        (None, true),
    ] {
        let (server, provider) = setup_with(json!({}));
        let daemon = provider.connector.resolve().await.unwrap();
        let primary = provider.routes.lock().unwrap()[0].clone();
        let mut other = primary.clone();
        other.default_effort = Some("high".into());
        timeout(Duration::from_secs(5), async {
            let (thread, mut peer) = tokio::join!(
                Thread::start(&daemon.path, &primary, &TEST_TOOLS, ThreadMode::Standalone),
                async {
                    let mut peer = server.connect().await;
                    peer.start_route("a", "test", None, |reply| {
                        reply["reasoningEffort"] = json!(observed);
                    })
                    .await;
                    peer
                }
            );
            let mut thread = thread.unwrap();
            let stop = tokio::sync::watch::Sender::new(false);
            let select = thread.select_route(&other, None, false, stop.subscribe());
            if observed == Some("high") {
                select.await.unwrap();
            } else {
                let (result, ()) = tokio::join!(select, peer.switch_route("a", "test", "high"));
                result.unwrap();
            }
            let route = if !restore {
                &other
            } else if let Some(effort) = observed {
                let (result, ()) = tokio::join!(
                    thread.select_route(&primary, None, true, stop.subscribe()),
                    peer.switch_route("a", "test", effort)
                );
                result.unwrap();
                &primary
            } else {
                let result = thread.park().resume(&primary, true, None).await;
                assert_eq!(result.err(), Some("unknown_primary_effort"));
                return;
            };

            // Neither route configures an override. The daemon must still
            // honor the selected default even when no update was needed.
            let attempt = Attempt::new(route, &request());
            let (reply, ()) = tokio::join!(thread.run("prompt".into(), attempt), async {
                let turn = peer.read("turn/start").await;
                if restore {
                    peer.ack(&turn, "one").await;
                    peer.send(json!({"method":"warning","params":{
                        "threadId":"a","message":"ignored model_reasoning_effort"
                    }}))
                    .await;
                } else {
                    peer.send(json!({"method":"thread/settings/updated","params":{
                        "threadId":"a","threadSettings":{"effort":"low"}
                    }}))
                    .await;
                    peer.ack(&turn, "one").await;
                }
                let cancel = peer.read("turn/interrupt").await;
                peer.reply(&cancel, json!({})).await;
            });
            let err = reply.unwrap().1.unwrap_err();
            assert!(
                format!("{err:#}").contains("configured reasoning effort"),
                "{err:#}"
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn settings_update_handles_shutdown_timeout_and_substitutions() {
    for case in [
        "shutdown",
        "timeout",
        "warning",
        "effort",
        "settings",
        "reply",
        "model_settings",
        "model_reply",
    ] {
        let (server, provider) = setup();
        let daemon = provider.connector.resolve().await.unwrap();
        let mut route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let mut thread = thread.unwrap();
        let stop = tokio::sync::watch::Sender::new(false);
        route.effort = Some("high".into());
        route.pass_cyber_tier = true;
        let switch = thread.select_route(&route, None, true, stop.subscribe());
        let serve = async {
            let update = peer.read("thread/settings/update").await;
            match case {
                "shutdown" => stop.send(true).unwrap(),
                "timeout" => {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(31)).await;
                    tokio::time::resume();
                }
                "effort" => {
                    peer.send(json!({"method":"warning","params":{
                        "message":"ignored `model_reasoning_effort`"
                    }}))
                    .await
                }
                "settings" => {
                    peer.send(json!({"method":"thread/settings/updated","params":{
                        "threadId":"a","threadSettings":{"effort":"low"}
                    }}))
                    .await
                }
                "reply" => {
                    peer.reply(&update, json!({"reasoningEffort":"medium"}))
                        .await
                }
                "model_settings" => {
                    peer.send(json!({"method":"thread/settings/updated","params":{
                        "threadId":"a","threadSettings":{"model":"wrong","effort":"high"}
                    }}))
                    .await
                }
                "model_reply" => peer.reply(&update, json!({"model":"wrong"})).await,
                _ => {
                    peer.send(json!({"method":"configWarning","params":{
                        "summary":"ignored `access_programs.cyber`"
                    }}))
                    .await;
                }
            }
        };
        let (result, ()) = timeout(Duration::from_secs(35), async {
            tokio::join!(switch, serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        match case {
            "shutdown" => assert!(format!("{error:#}").contains("shutting down")),
            "timeout" => assert!(matches!(
                classify_ai_error(&error),
                AiErrorClass::Transient { .. }
            )),
            "warning" => {
                assert!(format!("{error:#}").contains("did not accept the configured cyber tier"))
            }
            "model_settings" | "model_reply" => {
                assert!(format!("{error:#}").contains("configured model"))
            }
            _ => assert!(format!("{error:#}").contains("configured reasoning effort")),
        }
    }
}

#[tokio::test]
async fn account_effort_is_logged_without_enforcing_a_configured_override() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({"auto_start":false}));
    let serve = async {
        let mut peer = server.connect().await;
        peer.start_route("a", "test", None, |reply| {
            reply["reasoningEffort"] = json!("medium");
        })
        .await;
        let turn = peer.read("turn/start").await;
        peer.send(json!({"method":"configWarning","params":{
            "summary":"managed settings override model_reasoning_effort"
        }}))
        .await;
        peer.ack(&turn, "one").await;
        peer.send(json!({"method":"warning","params":{
            "threadId":"a", "message":"ignored model_reasoning_effort"
        }}))
        .await;
        peer.answer("a", "one", "ok").await;
        peer.done("a", "one").await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().content.as_deref(), Some("ok"));
    let records = usage_records(&log);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["effort"], "medium");
}

#[tokio::test]
async fn unconfigured_primary_tracks_settings_updates_for_fallback_and_reuse() {
    // 1. Same-model fallback whose target effort matches the stale initial
    // effort must not elide thread/settings/update after the daemon changes
    // effort during an unconfigured primary turn (whether before or after
    // turn/start ack, or with a null/unknown effort).
    for (before_ack, updated_effort) in [(true, Some("low")), (false, Some("low")), (false, None)] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup_with(json!({
            "auto_start": false,
            "fallbacks": [{"model": "test", "effort": "medium"}]
        }));
        let serve = async {
            let mut peer = server.connect().await;
            peer.start_route("a", "test", None, |reply| {
                reply["reasoningEffort"] = json!("medium");
            })
            .await;
            let turn = peer.read("turn/start").await;
            let update_event = json!({
                "method": "thread/settings/updated",
                "params": {
                    "threadId": "a",
                    "threadSettings": {"effort": updated_effort}
                }
            });
            if before_ack {
                peer.send(update_event).await;
                peer.ack(&turn, "one").await;
            } else {
                peer.ack(&turn, "one").await;
                peer.send(update_event).await;
            }
            peer.send(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "a",
                    "turn": {
                        "id": "one",
                        "status": "failed",
                        "error": {"codexErrorInfo": "cyberPolicy", "message": "refused"}
                    }
                }
            }))
            .await;
            peer.switch_route("a", "test", "medium").await;
            let retry = peer.read("turn/start").await;
            peer.ack(&retry, "two").await;
            peer.answer("a", "two", "fallback-ok").await;
            peer.done("a", "two").await;
        };
        let mut req = request();
        req.conversation_id = Some(uuid::Uuid::new_v4());
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(req), serve)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap().content.as_deref(), Some("fallback-ok"));
        let records = usage_records(&log);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["effort"], json!(updated_effort));
        assert_eq!(records[1]["effort"], "medium");
    }

    // 2. Reused primary turns log the updated effort rather than the stale
    // thread/start value.
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({"auto_start": false}));
    let conversation = uuid::Uuid::new_v4();
    let serve = async {
        let mut peer = server.connect().await;
        peer.start_route("a", "test", None, |reply| {
            reply["reasoningEffort"] = json!("medium");
        })
        .await;
        let first = peer.read("turn/start").await;
        peer.ack(&first, "one").await;
        peer.send(json!({
            "method": "thread/settings/updated",
            "params": {"threadId": "a", "threadSettings": {"effort": "low"}}
        }))
        .await;
        peer.answer("a", "one", "first-ok").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage": {"total": {"inputTokens": 100, "outputTokens": 10}}}),
        )
        .await;
        peer.done("a", "one").await;

        let second = peer.read("turn/start").await;
        peer.ack(&second, "two").await;
        peer.answer("a", "two", "second-ok").await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage": {"total": {"inputTokens": 200, "outputTokens": 20}}}),
        )
        .await;
        peer.done("a", "two").await;
    };
    let run = async {
        let mut first = request();
        first.conversation_id = Some(conversation);
        let reply = provider.generate_content(first).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("first-ok"));

        let mut second = request();
        second.conversation_id = Some(conversation);
        second.messages.push(crate::ai::AiMessage {
            role: AiRole::Assistant,
            content: Some("first-ok".into()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        });
        second.messages.push(crate::ai::AiMessage {
            role: AiRole::User,
            content: Some("next".into()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        });
        let reply = provider.generate_content(second).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("second-ok"));
    };
    timeout(Duration::from_secs(5), async { tokio::join!(run, serve) })
        .await
        .unwrap();
    let records = usage_records(&log);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["effort"], "low");
    assert_eq!(records[1]["effort"], "low");

    // 3. An unknown settings change (missing/null effort) prevents reusing the
    // parked thread for an unconfigured primary route without starting fresh.
    let (server, provider) = setup_with(json!({"auto_start": false}));
    let daemon = provider.connector.resolve().await.unwrap();
    let route = provider.routes.lock().unwrap()[0].clone();
    let (thread, mut peer) = tokio::join!(
        Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
        async {
            let mut peer = server.connect().await;
            peer.start_route("a", "test", None, |reply| {
                reply["reasoningEffort"] = json!("medium");
            })
            .await;
            peer
        }
    );
    let thread = thread.unwrap();
    let mut attempt = Attempt::new(&route, &request());
    attempt.conversation = Some(uuid::Uuid::new_v4());
    let (reply, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(thread.run("prompt".into(), attempt), async {
            let turn = peer.read("turn/start").await;
            peer.ack(&turn, "one").await;
            peer.send(json!({
                "method": "thread/settings/updated",
                "params": {"threadId": "a"}
            }))
            .await;
            peer.answer("a", "one", "ok").await;
            peer.event(
                "a",
                "one",
                "thread/tokenUsage/updated",
                json!({"tokenUsage": {"total": {"inputTokens": 100, "outputTokens": 10}}}),
            )
            .await;
            peer.done("a", "one").await;
        })
    })
    .await
    .unwrap();
    let (Some(Continuation::Idle(parked)), Ok(_)) = reply.unwrap() else {
        panic!("expected parked idle thread");
    };
    assert_eq!(
        parked.resume(&route, true, None).await.err(),
        Some("settings_changed")
    );

    // 4. An unknown settings change on an unconfigured primary turn clears
    // primary_effort so a subsequent fallback's select_route() cannot revive
    // the stale primary_effort on a later primary turn.
    let (server, provider) = setup_with(json!({
        "auto_start": false,
        "fallbacks": [{"model": "test", "effort": "medium"}]
    }));
    let daemon = provider.connector.resolve().await.unwrap();
    let routes = provider.routes.lock().unwrap().clone();
    let (primary, fallback) = (&routes[0], &routes[1]);
    let (thread, mut peer) = tokio::join!(
        Thread::start(&daemon.path, primary, &TEST_TOOLS, ThreadMode::Standalone),
        async {
            let mut peer = server.connect().await;
            peer.start_route("a", "test", None, |reply| {
                reply["reasoningEffort"] = json!("medium");
            })
            .await;
            peer
        }
    );
    let thread = thread.unwrap();
    let stage = uuid::Uuid::new_v4();
    let mut attempt = Attempt::new(primary, &request());
    attempt.conversation = Some(stage);
    attempt.has_next_route = true;
    let (reply, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(thread.run("prompt".into(), attempt), async {
            let turn = peer.read("turn/start").await;
            peer.ack(&turn, "one").await;
            peer.send(json!({
                "method": "thread/settings/updated",
                "params": {"threadId": "a", "threadSettings": {"effort": null}}
            }))
            .await;
            peer.send(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "a",
                    "turn": {
                        "id": "one",
                        "status": "failed",
                        "error": {"codexErrorInfo": "cyberPolicy", "message": "refused"}
                    }
                }
            }))
            .await;
        })
    })
    .await
    .unwrap();
    let (Some(Continuation::Idle(parked)), Err(_)) = reply.unwrap() else {
        panic!("expected parked thread after cyberPolicy refusal");
    };
    let (thread, ()) = timeout(Duration::from_secs(5), async {
        let stop = tokio::sync::watch::Sender::new(false);
        let resume_and_select = async {
            let mut thread = parked.resume(fallback, false, None).await.unwrap();
            thread
                .select_route(fallback, Some(stage), false, stop.subscribe())
                .await
                .unwrap();
            thread
        };
        tokio::join!(resume_and_select, peer.switch_route("a", "test", "medium"))
    })
    .await
    .unwrap();
    let mut fb_attempt = Attempt::new(fallback, &request());
    fb_attempt.conversation = Some(stage);
    let (reply, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(thread.run("retry".into(), fb_attempt), async {
            let turn = peer.read("turn/start").await;
            peer.ack(&turn, "two").await;
            peer.answer("a", "two", "fallback-ok").await;
            peer.event(
                "a",
                "two",
                "thread/tokenUsage/updated",
                json!({"tokenUsage": {"total": {"inputTokens": 100, "outputTokens": 10}}}),
            )
            .await;
            peer.done("a", "two").await;
        })
    })
    .await
    .unwrap();
    let (Some(Continuation::Idle(parked)), Ok(_)) = reply.unwrap() else {
        panic!("expected parked thread after fallback");
    };
    assert_eq!(
        parked.resume(primary, true, None).await.err(),
        Some("unknown_primary_effort")
    );
}

#[tokio::test]
async fn late_model_substitution_invalidates_the_active_turn() {
    for before_ack in [true, false] {
        let (server, provider) = setup_with(json!({"auto_start": false}));
        let serve = async {
            let mut peer = server.connect().await;
            peer.start_route("a", "test", None, |reply| {
                reply["reasoningEffort"] = json!("medium");
            })
            .await;
            let turn = peer.read("turn/start").await;
            let change = json!({
                "method": "thread/settings/updated",
                "params": {"threadId": "a", "threadSettings": {"model": "wrong"}}
            });
            if before_ack {
                peer.send(change).await;
                peer.ack(&turn, "one").await;
            } else {
                peer.ack(&turn, "one").await;
                peer.send(change).await;
            }
            let cancel = peer.read("turn/interrupt").await;
            peer.reply(&cancel, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("configured model"), "{err:#}");
    }
}

#[tokio::test]
async fn late_effort_substitution_invalidates_only_the_affected_turn() {
    for before_ack in [true, false] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let turn = peer.read("turn/start").await;
            if !before_ack {
                peer.ack(&turn, "one").await;
            }
            peer.send(json!({"method":"thread/settings/updated","params":{
                "threadId":"a", "threadSettings":{"effort":"low"}
            }}))
            .await;
            if before_ack {
                peer.ack(&turn, "one").await;
            }
            let cancel = peer.read("turn/interrupt").await;
            peer.reply(&cancel, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let err = result.unwrap_err();
        assert!(
            format!("{err:#}").contains("configured reasoning effort"),
            "{err:#}"
        );
    }
}

#[tokio::test]
async fn failed_route_update_does_not_submit_a_fallback_turn() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high",
            "cyber_access_program":"standard"}]
    }));
    let mut req = request();
    req.tools = None;
    let stage = req.conversation_id.unwrap();
    let serve = async {
        let mut peer = server.thread("a").await;
        let first = peer.read("turn/start").await;
        peer.recorded_failure(&first, "one").await;
        let update = peer.read("thread/settings/update").await;
        peer.send(json!({"id":update["id"],"error":{
            "code":-32600,"message":"model unavailable"
        }}))
        .await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("route update failed")
    );
    assert_eq!(usage_records(&log)[1]["outcome"], "setup_error");
    assert_eq!(
        waits(&log, "thread/settings/update")[0]["conversation"],
        json!(stage)
    );
}

#[tokio::test]
async fn route_update_warning_includes_the_decode_error() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.recorded_failure(&turn, "one").await;
        peer.read("thread/settings/update").await;
        peer.0.send(Message::text("{")).await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    let logs = fs::read_to_string(log.path()).unwrap();
    assert!(
        logs.lines()
            .any(|line| line.contains("Codex thread route update failed")
                && line.contains("invalid JSON from Codex daemon: EOF"))
    );
}

#[tokio::test]
async fn stale_response_provenance_cannot_route_a_cached_tool_result() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let mut req = request();
    provider.record_response_route(req.conversation_id, 1, Vec::new());
    assert_eq!(provider.response_model(&req), "alternate");
    req.messages.push(
        serde_json::from_value(json!({
            "role":"assistant","tool_calls":[
                {"id":"c1","function_name":"git_show","arguments":{"object":"HEAD"}}
            ]
        }))
        .unwrap(),
    );
    req.messages.push(
        serde_json::from_value(json!({
            "role":"tool","tool_call_id":"c1","content":"cached tool result"
        }))
        .unwrap(),
    );
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        let prompt = turn["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("cached tool result"));
        peer.ack(&turn, "one").await;
        peer.answer("a", "one", "primary").await;
        peer.done("a", "one").await;
    };
    let (answer, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(req.clone()), serve)
    })
    .await
    .unwrap();
    assert_eq!(answer.unwrap().content.as_deref(), Some("primary"));
    assert_eq!(provider.response_model(&req), "test");
}

#[tokio::test]
async fn fallback_tool_call_finishes_before_restoring_the_primary_route() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let client = async {
        let mut req = request();
        let tool = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(provider.response_model(&req), "alternate");
        // Provenance is bounded and can be evicted while the tool runs.
        provider.response_routes.lock().unwrap().clear();
        req.messages.push(tool.to_assistant_message());
        req.messages.push(
            serde_json::from_value(json!({
                "role":"tool","tool_call_id":"c1","content":"tool result"
            }))
            .unwrap(),
        );
        let answer = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(answer.content.as_deref(), Some("done"));
        assert_eq!(provider.response_model(&req), "alternate");
        req.messages.push(answer.to_assistant_message());
        req.messages.push(
            serde_json::from_value(json!({
                "role":"user","content":"next"
            }))
            .unwrap(),
        );
        assert_eq!(
            provider
                .generate_content(req)
                .await
                .unwrap()
                .content
                .as_deref(),
            Some("primary")
        );
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        let first = peer.read("turn/start").await;
        peer.recorded_failure(&first, "one").await;
        peer.switch_route("a", "alternate", "high").await;
        let second = peer.read("turn/start").await;
        peer.ack(&second, "two").await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":20,"outputTokens":2}}
            }),
        )
        .await;
        peer.send(json!({"id":99,"method":"item/tool/call","params":{
            "threadId":"a","turnId":"two","callId":"c1","namespace":null,
            "tool":"git_show","arguments":{"object":"HEAD"}
        }}))
        .await;
        let result = peer.tool_reply().await;
        assert_eq!(result["id"], 99, "{result}");
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({
                "tokenUsage":{"total":{"inputTokens":25,"outputTokens":3}}
            }),
        )
        .await;
        peer.answer("a", "two", "done").await;
        peer.done("a", "two").await;
        peer.switch_route("a", "test", "medium").await;
        let third = peer.read("turn/start").await;
        assert_eq!(third["params"]["threadId"], "a");
        peer.ack(&third, "three").await;
        peer.answer("a", "three", "primary").await;
        peer.done("a", "three").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejected_start_does_not_resume_even_on_a_live_thread() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.send(json!({"id":turn["id"],"error":{
            "data":{"codexErrorInfo":"cyberPolicy"}
        }}))
        .await;
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
    assert!(crate::ai::codex_cli::is_incomplete_error(&error));
    assert!(error.to_string().contains("before recording a turn"));
}

#[tokio::test]
async fn lost_failed_thread_does_not_open_a_new_connection() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.recorded_failure(&turn, "one").await;
        drop(peer);
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
    assert!(error.to_string().contains("lost its original thread"));
    let records = usage_records(&log);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["outcome"], "setup_error");
    assert_eq!(records[1]["prompt_bytes"], 0);
}

#[tokio::test]
async fn expired_or_mismatched_failed_turn_is_terminal() {
    let (server, provider) = setup();
    let daemon = provider.connector.resolve().await.unwrap();
    let route = provider.routes.lock().unwrap()[0].clone();
    for (expired, late_prepare) in [(false, false), (true, false), (false, true)] {
        let (thread, _peer) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
                server.thread("a")
            )
        })
        .await
        .unwrap();
        let mut req = request();
        let checked_at = if late_prepare {
            Instant::now() - Duration::from_secs(2)
        } else {
            Instant::now()
        };
        let old = Pending {
            stage: req.conversation_id.unwrap(),
            known: req.messages.len(),
            key: retry_hash(&req).unwrap(),
            tools_key: None,
            kind: PendingKind::FailedTurn {
                undelivered_tool: false,
            },
            expires: if late_prepare {
                checked_at + Duration::from_secs(1)
            } else if expired {
                checked_at
            } else {
                checked_at + RETAIN
            },
            thread: Continuation::Idle(thread.unwrap().park()),
        };
        if !expired && !late_prepare {
            req.system = Some("different instructions".into());
        }
        let result = prepare(&req, Some(old), ThreadUse::FailedTurn, checked_at);
        if late_prepare {
            assert!(
                result.is_ok(),
                "expiry during preparation must retain the turn"
            );
        } else {
            let err = result.err().unwrap();
            assert_eq!(classify_ai_error(&err), AiErrorClass::Fatal);
            assert!(err.to_string().contains("no matching live failed turn"));
        }
    }
}

#[test]
fn missing_fallback_continuation_is_terminal() {
    let req = request();
    for mode in [ThreadUse::FailedTurn, ThreadUse::FallbackTool] {
        let err = prepare(&req, None, mode, Instant::now()).err().unwrap();
        assert_eq!(classify_ai_error(&err), AiErrorClass::Fatal);
        assert!(err.to_string().contains("requires the original"));
    }
    assert!(prepare(&req, None, ThreadUse::Primary, Instant::now()).is_ok());
}

#[tokio::test]
async fn failed_fallback_logs_usage_without_queuing_a_retry() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    let serve = async {
        let mut primary = server.thread("a").await;
        let first = primary.read("turn/start").await;
        primary.ack(&first, "one").await;
        primary
            .event(
                "a",
                "one",
                "thread/tokenUsage/updated",
                json!({
                    "tokenUsage":{"total":{"inputTokens":10,"outputTokens":1}}
                }),
            )
            .await;
        primary
            .send(json!({"method":"turn/completed","params":{
                "threadId":"a", "turn":{"id":"one","status":"failed","error":{
                    "codexErrorInfo":"cyberPolicy","message":"refused"
                }}
            }}))
            .await;

        primary.switch_route("a", "alternate", "high").await;
        let second = primary.read("turn/start").await;
        primary.ack(&second, "two").await;
        primary
            .event(
                "a",
                "two",
                "thread/tokenUsage/updated",
                json!({
                    "tokenUsage":{"total":{"inputTokens":30,"outputTokens":4}}
                }),
            )
            .await;
        primary
            .send(json!({"method":"turn/completed","params":{
                "threadId":"a", "turn":{"id":"two","status":"failed","error":{
                    "codexErrorInfo":"rateLimitExceeded","message":"quota"
                }}
            }}))
            .await;
    };
    let charges = Arc::new(Mutex::new(Vec::new()));
    let recorded = charges.clone();
    let call = crate::ai::FAILED_USAGE.scope(
        Arc::new(move |model, usage| recorded.lock().unwrap().push((model, usage.total_tokens))),
        provider.generate_content(request()),
    );
    let (result, ()) = timeout(Duration::from_secs(5), async { tokio::join!(call, serve) })
        .await
        .unwrap();
    let error = result.unwrap_err();
    assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
    assert!(format!("{error:#}").contains("quota"));
    assert_eq!(
        *charges.lock().unwrap(),
        [("test".to_owned(), 11), ("alternate".to_owned(), 23)]
    );
    let records = usage_records(&log);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["input"], 10);
    assert_eq!(records[0]["output"], 1);
    assert_eq!(records[1]["input"], 20);
    assert_eq!(records[1]["output"], 3);
    assert_eq!(records[1]["outcome"], "error");
}
#[tokio::test]
async fn later_unfinished_assistant_text_invalidates_an_earlier_answer() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.ack(&turn, "one").await;
        peer.answer("a", "one", "earlier answer").await;
        peer.event(
            "a",
            "one",
            "item/agentMessage/delta",
            json!({"delta":"unfinished later text"}),
        )
        .await;
        peer.done("a", "one").await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("unfinished assistant text"));
}

#[tokio::test]
async fn terminal_error_uses_notification_only_when_details_are_missing() {
    let retry_after = crate::ai::DEFAULT_RETRY_AFTER;
    for (turn, message, class) in [
        (
            json!({"id":"one","status":"failed"}),
            "limited",
            AiErrorClass::RateLimit { retry_after },
        ),
        (
            json!({"id":"one","status":"interrupted","error":null}),
            "limited",
            AiErrorClass::RateLimit { retry_after },
        ),
        (
            json!({"id":"one","status":"failed","error":{"code":503,"message":"busy"}}),
            "busy",
            AiErrorClass::Transient { retry_after },
        ),
    ] {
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
                    "willRetry":false,"error":{"code":429,"message":"limited"}
                }),
            )
            .await;
            peer.event("a", "one", "turn/completed", json!({"turn":turn}))
                .await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert!(error.to_string().contains(message), "{error:#}");
        assert_eq!(classify_ai_error(&error), class);
    }
}

#[tokio::test]
async fn completed_turn_wins_over_an_earlier_error_notification() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let turn = peer.read("turn/start").await;
        peer.ack(&turn, "one").await;
        peer.answer("a", "one", "valid answer").await;
        peer.event(
            "a",
            "one",
            "error",
            json!({"willRetry":false,"error":{
                "codexErrorInfo":"other","message":"transient notification"
            }}),
        )
        .await;
        peer.done("a", "one").await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().content.as_deref(), Some("valid answer"));
}

#[tokio::test]
async fn only_the_tool_error_envelope_marks_output_as_failed() {
    for (text, success) in [
        (r#"{"error":"failed"}"#, false),
        (r#"{"error":"field","warning":"repeat"}"#, true),
        (r#"{"error":"field","count":3}"#, true),
        (r#"{"error":{"code":1}}"#, true),
        (r#"{"error":false}"#, true),
        (r#"{"error":null}"#, true),
    ] {
        let (server, provider) = setup();
        timeout(Duration::from_secs(5), async {
            let (mut req, mut peer) = tokio::join!(follow_up(&provider), async {
                let mut peer = server.thread("a").await;
                tool_call(&mut peer).await;
                peer
            });
            req.messages.last_mut().unwrap().content = Some(text.into());
            let (answer, ()) = tokio::join!(provider.generate_content(req), async {
                let reply = peer.tool_reply().await;
                assert_eq!(reply["result"]["success"], success, "{text}");
                assert_eq!(reply["result"]["contentItems"][0]["text"], text);
                peer.answer("a", "one", "done").await;
                peer.done("a", "one").await;
            });
            answer.unwrap();
        })
        .await
        .unwrap();
    }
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
                .is_some()
        );
    };
    let serve =
        async {
            let mut peer = server.connect().await;
            let role = peer.start("a", |_| {}).await;
            assert!(!role.contains("RESPONSE FORMAT"));
            let tool_id = tool_call(&mut peer).await;
            let first = peer.tool_reply().await;
            assert_eq!(first["id"], tool_id);
            assert_eq!(
                first["result"],
                json!({"success":true,"contentItems":[{"type":"inputText","text":"tool-response"}]})
            );
            peer.answer("a", "one", "abandoned answer").await;
            peer.event("a", "one", "error", json!({"willRetry": true}))
                .await;
            peer.answer("a", "other", "stale").await;
            peer.answer("b", "one", "unrelated").await;
            let totals = json!({"inputTokens":220,"outputTokens":14,"cachedInputTokens":180});
            peer.event(
                "a",
                "one",
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{"total":totals}}),
            )
            .await;
            peer.send(call(json!("r2"), "c2")).await;
            let second = peer.tool_reply().await;
            assert_eq!(second["id"], "r2");
            assert_eq!(second["result"]["contentItems"][0]["text"], "last-result");
            peer.answer("a", "one", "final").await;
            peer.event("a", "one", "thread/tokenUsage/updated", json!({
            "tokenUsage":{"total":{"inputTokens":350,"outputTokens":21,"cachedInputTokens":295}}
        })).await;
            peer.done("a", "one").await;
        };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn regressed_tool_usage_preserves_the_last_billed_total() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup();
    let client = async {
        let mut req = follow_up(&provider).await;
        let second = provider.generate_content(req.clone()).await.unwrap();
        assert!(second.usage.is_none());
        req.messages.push(second.to_assistant_message());
        req.messages.push(
            serde_json::from_value(json!({
                "role":"tool","tool_call_id":"c2","content":"second result"
            }))
            .unwrap(),
        );
        let usage = provider.generate_content(req).await.unwrap().usage.unwrap();
        assert_eq!(usage.prompt_tokens, 50);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cached_tokens, Some(40));
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        tool_call(&mut peer).await; // 100 input, 10 output, 80 cached
        peer.tool_reply().await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":90,"outputTokens":9,"cachedInputTokens":70}}}),
        )
        .await;
        peer.send(call(json!("r2"), "c2")).await;
        peer.tool_reply().await;
        peer.answer("a", "one", "final").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":150,"outputTokens":15,"cachedInputTokens":120}}}),
        )
        .await;
        peer.done("a", "one").await;
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
    let records = usage_records(&log);
    assert_eq!(records.len(), 3);
    for record in &records {
        assert_eq!(record["thread"], "a");
        assert_eq!(record["turn"], "one");
    }
    assert!(records[1]["input"].is_null());
    assert_eq!(records[2]["input"], 50);
    assert_eq!(records[2]["output"], 5);
    assert_eq!(records[2]["cached_input"], 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_calls_use_the_session_runner_and_release_inference_permits() {
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;

    struct Session {
        count: usize,
        permits: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait::async_trait]
    impl crate::ai::LlmSession for Session {
        type Output = String;
        fn system_prompt(&self) -> String {
            "original-system".into()
        }
        fn initial_user_prompt(&self) -> String {
            "initial-question".into()
        }
        fn tools(&self) -> Option<Vec<AiTool>> {
            request().tools
        }
        async fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
            assert_eq!(self.permits.available_permits(), 1);
            assert_eq!(name, "git_show");
            assert_eq!(args, json!({"object":"HEAD"}));
            self.count += 1;
            match self.count {
                1 => Ok(json!("first output")),
                2 => anyhow::bail!("lookup failed"),
                _ => panic!("extra call"),
            }
        }
        fn validate(
            &mut self,
            response: &AiResponse,
        ) -> Result<String, crate::ai::ValidationError> {
            Ok(response.content.clone().unwrap())
        }
    }

    for budget in [3, 4] {
        let (server, provider) = setup();
        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let limited = ConcurrencyLimitedProvider::new(Arc::new(provider), permits.clone());
        let runner = crate::ai::SessionRunner::new(&limited).with_max_turns(budget);
        let mut session = Session { count: 0, permits };
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer.send(call(json!("r2"), "c2")).await;
            let first = peer.tool_reply().await;
            assert_eq!(first["result"]["contentItems"][0]["text"], "first output");
            if budget == 3 {
                let cancel = peer.read("turn/interrupt").await;
                // Parallel calls may already be in flight when the tool
                // budget runs out. Even a server ID matching our interrupt
                // is not its reply. Only the approval should get an error.
                peer.send(call(cancel["id"].clone(), "c3")).await;
                peer.send(call(json!("r4"), "c4")).await;
                peer.expect_rejection(&json!({"id":19})).await;
                peer.reply(&cancel, json!({})).await;
                peer.event(
                    "a",
                    "one",
                    "turn/completed",
                    json!({"turn":{"id":"one","status":"interrupted"}}),
                )
                .await;
                peer.event(
                    "a",
                    "one",
                    "item/completed",
                    json!({
                        "item":{"type":"dynamicToolCall", "id":"c2","status":"failed"}
                    }),
                )
                .await;
                for id in ["r2", "r4"] {
                    peer.send(json!({"method":"serverRequest/resolved",
                        "params":{"threadId":"a","requestId":id}}))
                        .await;
                }
                let req = peer.read("turn/start").await;
                assert_eq!(req["params"]["threadId"], "a");
                let text = req["params"]["input"][0]["text"].as_str().unwrap();
                for part in ["TURN BUDGET EXHAUSTED", "lookup failed"] {
                    assert!(text.contains(part), "{text}");
                }
                assert!(!text.contains("initial-question"), "{text}");
                assert!(!text.contains("first output"), "{text}");
                peer.ack(&req, "two").await;
                peer.answer("a", "two", "final").await;
                peer.done("a", "two").await;
            } else {
                let second = peer.tool_reply().await;
                assert_eq!(second["id"], "r2");
                assert_eq!(second["result"]["success"], false);
                assert_eq!(
                    second["result"]["contentItems"][0]["text"],
                    r#"{"error":"lookup failed"}"#
                );
                peer.answer("a", "one", "final").await;
                peer.done("a", "one").await;
            }
        };
        let (answer, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(runner.run(&mut session), serve)
        })
        .await
        .unwrap();
        assert_eq!(answer.unwrap().output, "final");
        assert_eq!(session.count, 2);
    }
}

async fn final_request(provider: &dyn AiProvider) -> AiRequest {
    let mut req = follow_up(provider).await;
    req.tools = None;
    req.messages.push(
        serde_json::from_value(json!({
            "role":"user", "content":"TURN BUDGET EXHAUSTED: synthesize now."
        }))
        .unwrap(),
    );
    req
}

#[tokio::test]
async fn cancelled_final_request_retains_admission_until_interrupt_finishes() {
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;

    let (server, provider) = setup();
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    let limited = ConcurrencyLimitedProvider::new(Arc::new(provider), permits.clone());
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(final_request(&limited), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        let cancel = tokio::select! {
            cmd = peer.read("turn/interrupt") => cmd,
            _ = limited.generate_content(req) => panic!("synthesis returned before interrupt"),
        };
        assert_eq!(permits.available_permits(), 0);
        peer.reply(&cancel, json!({})).await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{"id":"one","status":"interrupted"}}),
        )
        .await;
        drop(permits.acquire().await.unwrap());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queued_interrupt_accounts_once_even_if_the_caller_disappears() {
    for cancelled in [true, false] {
        let (server, provider) = setup();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        timeout(Duration::from_secs(5), async {
            let (req, mut peer) = tokio::join!(final_request(&provider), async {
                let mut peer = server.thread("a").await;
                tool_call(&mut peer).await;
                peer
            });
            let daemon = provider.connector.resolve().await.unwrap();
            let pending = daemon.take(req.conversation_id.unwrap()).unwrap();
            let Continuation::Tool(waiting) = pending.thread else {
                panic!("missing pending tool")
            };
            let route = provider.routes.lock().unwrap()[0].clone();
            let mut attempt = Attempt::new(&route, &req);
            let usage = crate::ai::FAILED_USAGE
                .scope(
                    Arc::new(move |model, usage| tx.send((model, usage)).unwrap()),
                    async { super::super::usage::RequestUsage::new() },
                )
                .await;
            usage.track(&mut attempt);
            drop(usage);
            if !cancelled {
                tool_usage(&mut peer).await;
                peer.event(
                    "a",
                    "one",
                    "turn/completed",
                    json!({
                        "turn":{"id":"one","status":"failed","error":{"code":429}}
                    }),
                )
                .await;
            }
            // Poll once on this current-thread runtime so the interrupt is
            // queued but the actor cannot have consumed it yet.
            let mut finish = Box::pin(waiting.finish(&mut attempt));
            assert!(futures_util::poll!(&mut finish).is_pending());
            if cancelled {
                drop(finish);
                let stop = peer.read("turn/interrupt").await;
                tool_usage(&mut peer).await;
                peer.reply(&stop, json!({})).await;
            } else {
                let (result, ()) = tokio::join!(finish, peer.expect_close_after_terminal());
                let error = result.err().unwrap();
                assert!(
                    matches!(classify_ai_error(&error), AiErrorClass::RateLimit { .. }),
                    "{error:#}"
                );
            }
            drop(attempt);
            let (model, usage) = rx.recv().await.unwrap();
            assert_eq!(model, "test");
            assert_eq!(usage.total_tokens, 45);
            assert!(rx.recv().await.is_none());
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn late_interrupt_owns_usage_even_if_cleanup_outlives_the_caller() {
    let (server, provider) = setup();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(final_request(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        // An invalid RPC ends the tool wait before synthesis can queue.
        peer.send(json!({"id":"unexpected","result":{}})).await;
        let cancel = peer.read("turn/interrupt").await;
        let daemon = provider.connector.resolve().await.unwrap();
        let pending = daemon.take(req.conversation_id.unwrap()).unwrap();
        let Continuation::Tool(waiting) = pending.thread else {
            panic!("missing pending tool")
        };
        let route = provider.routes.lock().unwrap()[0].clone();
        let mut attempt = Attempt::new(&route, &req);
        crate::ai::FAILED_USAGE
            .scope(
                Arc::new(move |model, usage| tx.send((model, usage)).unwrap()),
                async { super::super::usage::RequestUsage::new().track(&mut attempt) },
            )
            .await;
        let mut finish = Box::pin(waiting.finish(&mut attempt));
        assert!(futures_util::poll!(&mut finish).is_pending());
        drop(finish);
        drop(attempt);
        tool_usage(&mut peer).await;
        peer.event(
            "a",
            "other",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":900,"outputTokens":300}}}),
        )
        .await;
        peer.reply(&cancel, json!({})).await;
        let (model, usage) = rx.recv().await.unwrap();
        assert_eq!(model, "test");
        assert_eq!(usage.total_tokens, 45);
        assert!(rx.recv().await.is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interrupt_accounts_for_queued_tools_without_new_counters() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":100,"outputTokens":10}}}),
        )
        .await;
        peer.send(call(json!("r1"), "c1")).await;
        tool_usage(&mut peer).await;
        peer.send(call(json!("r2"), "c2")).await;
        peer.ack(&start, "one").await;
        let cancel = peer.read("turn/interrupt").await;
        peer.reply(&cancel, json!({})).await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{"id":"one","status":"interrupted"}}),
        )
        .await;
        let next = peer.read("turn/start").await;
        peer.ack(&next, "two").await;
        peer.answer("a", "two", "answer").await;
        peer.done("a", "two").await;
    };
    let client = async {
        let req = final_request(&provider).await;
        let reply = provider.generate_content(req).await.unwrap();
        assert_eq!(reply.usage.unwrap().total_tokens, 45);
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interruption_keeps_usage_and_terminal_failure_in_both_orders() {
    for (early, failed) in [(true, false), (false, false), (true, true), (false, true)] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            let cancel = peer.read("turn/interrupt").await;
            if !early {
                peer.reply(&cancel, json!({})).await;
            }
            let usage = json!({"tokenUsage":{"total":{"inputTokens":130,"outputTokens":14}}});
            if !early || failed {
                peer.event("a", "one", "thread/tokenUsage/updated", usage.clone())
                    .await;
            }
            let end = if failed {
                json!({"turn":{"id":"one","status":"failed","error":{
                    "codexErrorInfo":"cyberPolicy","message":"synthetic terminal rejection"
                }}})
            } else {
                json!({"turn":{"id":"one","status":"interrupted"}})
            };
            peer.event("a", "one", "turn/completed", end).await;
            if early {
                if !failed {
                    // Completion alone does not close the accounting window.
                    peer.event("a", "one", "thread/tokenUsage/updated", usage)
                        .await;
                }
                peer.reply(&cancel, json!({})).await;
            }
            if !failed {
                let next = peer.read("turn/start").await;
                peer.ack(&next, "two").await;
                peer.answer("a", "two", "answer without new counters").await;
                peer.done("a", "two").await;
            }
        };
        let client = async {
            let req = final_request(&provider).await;
            let answer = provider.generate_content(req).await;
            if failed {
                let err = answer.unwrap_err();
                assert!(super::super::is_incomplete_error(&err), "{err:#}");
                assert!(
                    err.to_string().contains("synthetic terminal rejection"),
                    "{err:#}"
                );
            } else {
                let reply = answer.unwrap();
                assert_eq!(reply.usage.unwrap().total_tokens, 34);
                assert_eq!(
                    reply.content.as_deref(),
                    Some("answer without new counters")
                );
            }
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
        let records = usage_records(&log);
        let billed: u64 = records
            .iter()
            .map(|r| r["input"].as_u64().unwrap_or(0) + r["output"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(billed, 144);
    }
}

#[tokio::test]
async fn interrupted_usage_after_both_confirmations_keeps_the_thread() {
    for before_ack in [false, true] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            let cancel = peer.read("turn/interrupt").await;
            peer.reply(&cancel, json!({})).await;
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
            if !before_ack {
                tool_usage(&mut peer).await;
            }
            let next = peer.read("turn/start").await;
            tool_usage(&mut peer).await;
            tool_usage(&mut peer).await;
            let text = next["params"]["input"][0]["text"].as_str().unwrap();
            assert!(!text.contains("initial-question"));
            peer.ack(&next, "two").await;
            if before_ack {
                peer.event(
                    "a",
                    "two",
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"total":{"inputTokens":150,"outputTokens":20}}}),
                )
                .await;
            }
            peer.answer("a", "two", "answer").await;
            peer.done("a", "two").await;
        };
        let client = async {
            let req = final_request(&provider).await;
            let answer = provider.generate_content(req).await.unwrap();
            assert_eq!(
                answer.usage.unwrap().total_tokens,
                if before_ack { 60 } else { 45 }
            );
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
        let records = usage_records(&log);
        assert_eq!(records.len(), 3);
        assert_eq!(records[1]["input_kind"], "interrupt");
        assert_eq!(records[1]["turn"], "one");
        assert_eq!(records[1]["input"], 40);
        assert_eq!(records[1]["output"], 5);
        assert_eq!(records[1]["cached_input"], 20);
        assert_eq!(records[2]["continued"], true);
        if before_ack {
            assert_eq!(records[2]["input"], 10);
            assert_eq!(records[2]["output"], 5);
        }
    }
}

#[tokio::test]
async fn final_handoff_waits_for_pending_errors_and_cleanup() {
    for (code, stop) in [
        (429, "ack"),
        (503, "ack"),
        (429, "failed"),
        (503, "unknown"),
    ] {
        let (server, provider) = setup();
        timeout(Duration::from_secs(6), async {
            let (req, mut peer) = tokio::join!(final_request(&provider), async {
                let mut peer = server.thread("a").await;
                tool_call(&mut peer).await;
                peer
            });
            peer.send(json!({"method":"thread/status/changed","params":{
                "threadId":"a","status":{"type":"active"}
            }}))
            .await;
            peer.event(
                "a",
                "one",
                "error",
                json!({
                    "willRetry":false,"error":{"code":code,"message":"pending diagnostic"}
                }),
            )
            .await;
            // The actor must be waiting for a terminal event before
            // synthesis queues its interrupt.
            peer.0.send(Message::Ping(vec![1].into())).await.unwrap();
            assert!(matches!(peer.0.next().await, Some(Ok(Message::Pong(_)))));
            let serve = async move {
                let cancel = peer.read("turn/interrupt").await;
                match stop {
                    "failed" => {
                        peer.event(
                            "a",
                            "one",
                            "turn/completed",
                            json!({
                                "turn":{"id":"one","status":"failed",
                                    "error":{"code":403,"message":"definitive error"}}
                            }),
                        )
                        .await
                    }
                    "ack" => peer.reply(&cancel, json!({})).await,
                    _ => return,
                }
                peer.expect_close_after_terminal().await;
            };
            let (reply, ()) = tokio::join!(provider.generate_content(req), serve);
            let err = reply.unwrap_err();
            let message = match stop {
                "failed" => "definitive error",
                "ack" => "pending diagnostic",
                _ => "termination unknown",
            };
            assert!(err.to_string().contains(message), "{err:#}");
            assert!(
                matches!(
                    (stop, code, classify_ai_error(&err)),
                    ("ack", 429, AiErrorClass::RateLimit { .. })
                        | ("ack", 503, AiErrorClass::Transient { .. })
                        | ("failed" | "unknown", _, AiErrorClass::Fatal)
                ),
                "{err:#}"
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn final_handoff_preserves_terminal_diagnostics_and_backoff() {
    for ack in ["before", "after", "missing"] {
        for (status, code, notice) in [
            ("failed", 429, false),
            ("failed", 503, false),
            ("interrupted", 429, true),
            ("interrupted", 403, true),
            ("interrupted", 403, false),
        ] {
            let (server, provider) = setup();
            timeout(Duration::from_secs(5), async {
                let (req, mut peer) = tokio::join!(final_request(&provider), async {
                    let mut peer = server.thread("a").await;
                    tool_call(&mut peer).await;
                    peer
                });
                let serve = async {
                    let stop = peer.read("turn/interrupt").await;
                    if ack == "before" {
                        peer.reply(&stop, json!({})).await;
                    }
                    let mut error = json!({"code":code,"message":"terminal diagnostic"});
                    if code == 403 {
                        error["codexErrorInfo"] = json!("cyberPolicy");
                    }
                    let mut end = json!({"turn":{"id":"one","status":status}});
                    if notice {
                        peer.event(
                            "a",
                            "one",
                            "error",
                            json!({"error":error,"willRetry":false}),
                        )
                        .await;
                    } else {
                        end["turn"]["error"] = error;
                    }
                    peer.event("a", "one", "turn/completed", end).await;
                    if ack == "after" {
                        peer.reply(&stop, json!({})).await;
                    }
                    assert!(matches!(
                        peer.0.next().await,
                        None | Some(Err(_) | Ok(Message::Close(_)))
                    ));
                };
                let (reply, ()) = tokio::join!(provider.generate_content(req), serve);
                let err = reply.unwrap_err();
                assert!(err.to_string().contains("terminal diagnostic"), "{err:#}");
                assert_eq!(super::super::is_incomplete_error(&err), code == 403);
                assert!(matches!(
                    (code, classify_ai_error(&err)),
                    (429, AiErrorClass::RateLimit { .. })
                        | (503, AiErrorClass::Transient { .. })
                        | (403, AiErrorClass::Fatal)
                ));
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_during_final_interrupt_reports_shutdown() {
    timeout(Duration::from_secs(5), async {
        let (thread, mut peer, attempt, route) = stream_thread().await;
        let stop = tokio::sync::watch::Sender::new(false);
        let (reply, _) = tokio::join!(
            thread.run_until("original-system".into(), attempt, stop.subscribe()),
            tool_call(&mut peer)
        );
        let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
            panic!("expected a tool request");
        };
        let mut next = Attempt::new(&route, &request());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::ai::FAILED_USAGE.sync_scope(
            Arc::new(move |model, usage| tx.send((model, usage)).unwrap()),
            || super::super::usage::RequestUsage::new().track(&mut next),
        );
        let (result, ()) = tokio::join!(waiting.finish(&mut next), async {
            let cancel = peer.read("turn/interrupt").await;
            stop.send(true).unwrap();
            tool_usage(&mut peer).await;
            peer.reply(&cancel, json!({})).await;
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
        });
        assert_eq!(result.err().unwrap().to_string(), "Codex is shutting down");
        drop(next);
        let (model, usage) = rx.try_recv().unwrap();
        assert_eq!(model, "test");
        assert_eq!(usage.total_tokens, 45);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn final_turn_requires_both_ack_and_matching_interruption() {
    for status in ["failed", "completed", "other-turn", "no-ack", "no-event"] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            let cancel = peer.read("turn/interrupt").await;
            if status != "no-ack" {
                peer.reply(&cancel, json!({})).await;
            }
            if status != "no-event" {
                let id = if status == "other-turn" {
                    "other"
                } else {
                    "one"
                };
                let state = match status {
                    "failed" | "completed" => status,
                    _ => "interrupted",
                };
                peer.event(
                    "a",
                    id,
                    "turn/completed",
                    json!({"turn":{"id":id, "status":state}}),
                )
                .await;
            }
        };
        let client = async {
            let req = final_request(&provider).await;
            let err = provider.generate_content(req).await.unwrap_err();
            assert!(
                err.to_string().contains("interruption not confirmed"),
                "{status}: {err:#}"
            );
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn tool_wait_rejects_thread_replacement_before_the_interrupt() {
    for change in [
        json!({"method":"thread/closed","params":{"threadId":"a"}}),
        json!({"method":"thread/started","params":{"thread":{"id":"a"}}}),
        json!({"method":"thread/status/changed","params":{"threadId":"a","status":{"type":"notLoaded"}}}),
        json!({"method":"thread/status/changed","params":{"threadId":"a","status":{"type":"systemError"}}}),
        json!({"method":"turn/started","params":{"threadId":"a","turn":{"id":"other"}}}),
    ] {
        let (server, provider) = setup();
        timeout(Duration::from_secs(5), async {
            let (req, mut peer) = tokio::join!(final_request(&provider), async {
                let mut peer = server.thread("a").await;
                tool_call(&mut peer).await;
                peer
            });
            peer.send(change).await;
            // The waiting actor itself must stop; don't queue synthesis yet.
            let stop = peer.read("turn/interrupt").await;
            peer.reply(&stop, json!({})).await;
            let err = provider.generate_content(req).await.unwrap_err();
            assert!(err.to_string().contains("thread changed"), "{err:#}");
            peer.expect_close_after_terminal().await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn final_turn_rejects_lifecycle_changes_between_confirmations() {
    for ack_first in [true, false] {
        let mut changes = vec![
            json!({"method":"thread/closed","params":{"threadId":"a"}}),
            json!({"method":"turn/started","params":{"threadId":"a","turn":{"id":"other"}}}),
            json!({"method":"thread/status/changed","params":{"threadId":"a","status":{"type":"active"}}}),
        ];
        if !ack_first {
            // Parallel calls are only valid until the turn completes.
            changes.push(call(json!("late"), "c2"));
        }
        for change in changes {
            let (server, provider) = setup();
            timeout(Duration::from_secs(5), async {
                let (req, mut peer) = tokio::join!(final_request(&provider), async {
                    let mut peer = server.thread("a").await;
                    tool_call(&mut peer).await;
                    peer
                });
                let serve = async {
                    let cancel = peer.read("turn/interrupt").await;
                    for ack in [ack_first, !ack_first] {
                        if ack {
                            peer.reply(&cancel, json!({})).await;
                        } else {
                            peer.event(
                                "a",
                                "one",
                                "turn/completed",
                                json!({"turn":{"id":"one","status":"interrupted"}}),
                            )
                            .await;
                        }
                        if ack == ack_first {
                            peer.send(change.clone()).await;
                        }
                    }
                    peer.expect_close_after_terminal().await;
                };
                let (reply, ()) = tokio::join!(provider.generate_content(req), serve);
                let err = reply.unwrap_err();
                assert!(
                    err.to_string().contains("interruption not confirmed"),
                    "{err:#}"
                );
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn final_turn_rejects_settings_substitutions_on_either_side_of_ack() {
    for before_ack in [true, false] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            let cancel = peer.read("turn/interrupt").await;
            if !before_ack {
                peer.reply(&cancel, json!({})).await;
            }
            peer.send(json!({"method":"thread/settings/updated","params":{
                "threadId":"a", "threadSettings":{"model":"unexpected","effort":"medium"}
            }}))
            .await;
            if before_ack {
                peer.reply(&cancel, json!({})).await;
            }
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
            assert!(matches!(
                peer.0.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
        };
        let client = async {
            let req = final_request(&provider).await;
            let err = provider.generate_content(req).await.unwrap_err();
            assert!(
                err.to_string().contains("interruption not confirmed"),
                "{err:#}"
            );
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn final_turn_reports_the_terminal_tool_error_without_replay() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(final_request(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{
                "id":"one","status":"failed",
                "error":{"codexErrorInfo":"cyberPolicy","message":"refused before synthesis"}
            }}),
        )
        .await;
        let (reply, ()) = tokio::join!(
            provider.generate_content(req),
            peer.expect_close_after_terminal()
        );
        let error = reply.unwrap_err();
        assert!(super::super::is_incomplete_error(&error), "{error:#}");
        assert!(
            error.to_string().contains("refused before synthesis"),
            "{error:#}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interrupt_progress_closes_only_the_usage_gap_it_bills() {
    use crate::ai::UNATTRIBUTED_USAGE as GAP;

    async fn report(peer: &mut Peer, turn: &str, input: usize, output: usize) {
        peer.event(
            "a",
            turn,
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":input,"outputTokens":output}}}),
        )
        .await;
    }

    // The first turn has no counters. The next publishes a tool before
    // any usage arrives. Only the first increase spans the missing bill.
    // Changing models for synthesis opens a separate gap.
    for (model, during_stop, late, expected) in [
        (
            "test",
            true,
            true,
            vec![(GAP, 110), ("test", 45), ("test", 15)],
        ),
        ("test", false, true, vec![(GAP, 155), ("test", 15)]),
        ("test", false, false, vec![(GAP, 170)]),
        (
            "alternate",
            true,
            true,
            vec![(GAP, 110), ("alternate", 45), (GAP, 15)],
        ),
    ] {
        let (server, provider) = setup_with(json!({
            "effort":"medium", "fallbacks":[{"model":model,"effort":"high"}]
        }));
        let serve = async {
            let mut peer = server.thread("a").await;
            let first = peer.read("turn/start").await;
            peer.recorded_failure(&first, "zero").await;
            peer.switch_route("a", model, "high").await;
            let tool = peer.read("turn/start").await;
            peer.ack(&tool, "one").await;
            peer.send(call(json!("r1"), "c1")).await;
            let cancel = peer.read("turn/interrupt").await;
            if during_stop {
                report(&mut peer, "one", 100, 10).await;
            }
            peer.reply(&cancel, json!({})).await;
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
            peer.switch_route("a", "test", "medium").await;
            let next = peer.read("turn/start").await;
            if late {
                report(&mut peer, "one", 140, 15).await;
            } else {
                report(&mut peer, "one", 0, 0).await;
            }
            peer.ack(&next, "two").await;
            report(&mut peer, "two", 150, 20).await;
            peer.answer("a", "two", "answer").await;
            peer.done("a", "two").await;
        };
        let client = async {
            let mut req = request();
            let reply = provider.generate_content(req.clone()).await.unwrap();
            assert!(reply.usage.is_none());
            req.messages.push(reply.to_assistant_message());
            req.tools = None;
            req.messages.extend(
                serde_json::from_value::<Vec<_>>(json!([
                    {"role":"tool","tool_call_id":"c1","content":"output"},
                    {"role":"user","content":"synthesize now"}
                ]))
                .unwrap(),
            );
            let answer = provider.generate_content(req.clone()).await.unwrap();
            assert_eq!(answer.usage.unwrap().total_tokens, 170);
            let provenance = provider.response_provenance(&req).unwrap();
            let billed: Vec<_> = provenance
                .usage_by_model
                .iter()
                .filter(|(_, usage)| usage.total_tokens > 0)
                .map(|(model, usage)| (model.as_str(), usage.total_tokens))
                .collect();
            assert_eq!(billed, expected);
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn final_turn_keeps_cross_model_billing_unattributed_after_interruption() {
    for late in [false, true] {
        let (log, _guard, _other) = capture_log();
        let (thread, mut peer, attempt, mut route) = stream_thread().await;
        let (reply, ()) = tokio::join!(thread.run("original-system".into(), attempt), async {
            if late {
                tool_call(&mut peer).await;
            } else {
                // A tool request can arrive with no usage at all.
                let turn = peer.read("turn/start").await;
                peer.ack(&turn, "one").await;
                peer.send(call(json!("r1"), "c1")).await;
            }
        });
        let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
            panic!("expected a tool request");
        };
        let serve = async {
            let cancel = peer.read("turn/interrupt").await;
            if late {
                tool_usage(&mut peer).await;
            }
            peer.reply(&cancel, json!({})).await;
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
            peer.switch_route("a", "another", "medium").await;
            let start = peer.read("turn/start").await;
            peer.ack(&start, "two").await;
            peer.event(
                "a",
                "two",
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{"total":{"inputTokens":150,"outputTokens":20}}}),
            )
            .await;
            peer.answer("a", "two", "answer").await;
            peer.done("a", "two").await;
        };
        let client = async {
            route.model = "another".into();
            let mut next = Attempt::new(&route, &request());
            let parked = waiting.finish(&mut next).await.unwrap();
            let mut thread = parked
                .resume(&route, true, next.conversation)
                .await
                .unwrap();
            thread
                .select_route(&route, next.conversation, true, protocol::shutdown_signal())
                .await
                .unwrap();
            let (_, answer) = thread
                .run_with_tools("question".into(), next, false)
                .await
                .unwrap();
            assert_eq!(
                answer.unwrap().usage.unwrap().total_tokens,
                if late { 15 } else { 170 }
            );
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
        let records = usage_records(&log);
        assert_eq!(records[0]["unattributed"], false);
        if late {
            // 110 at tool delivery, 45 more on the original model,
            // then 15 across the model change. Never bill the 45 twice.
            assert_eq!(records.len(), 3);
            assert_eq!(records[1]["input_kind"], "interrupt");
            assert_eq!(records[1]["model"], records[0]["model"]);
            assert_eq!(records[1]["input"], 40);
            assert_eq!(records[1]["output"], 5);
            assert_eq!(records[1]["unattributed"], false);
        }
        assert_eq!(records.last().unwrap()["unattributed"], true);
    }
}

#[tokio::test]
async fn final_turn_bills_inline_calls_but_requires_fresh_usage_for_reuse() {
    for repeated in [None, Some((115, 12)), Some((130, 14))] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            let cancel = peer.read("turn/interrupt").await;
            peer.reply(&cancel, json!({})).await;
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
            let next = peer.read("turn/start").await;
            peer.ack(&next, "two").await;
            peer.event(
                "a",
                "two",
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{"total":{"inputTokens":130,"outputTokens":14}}}),
            )
            .await;
            let mut tool = call(json!("r2"), "c2");
            tool["params"]["turnId"] = json!("two");
            peer.send(tool).await;
            assert_eq!(peer.tool_reply().await["result"]["success"], false);
            if let Some((input, output)) = repeated {
                peer.event(
                    "a",
                    "two",
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"total":{"inputTokens":input,"outputTokens":output}}}),
                )
                .await;
            }
            peer.answer("a", "two", "answer with no fresh total").await;
            peer.done("a", "two").await;
        };
        let client = async {
            let req = final_request(&provider).await;
            let stage = req.conversation_id.unwrap();
            let reply = provider.generate_content(req).await.unwrap();
            assert_eq!(reply.usage.unwrap().total_tokens, 34);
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
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn zero_synthesis_total_cannot_establish_a_missing_usage_boundary() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.send(call(json!("r1"), "c1")).await;
        let cancel = peer.read("turn/interrupt").await;
        peer.reply(&cancel, json!({})).await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{"id":"one","status":"interrupted"}}),
        )
        .await;
        let next = peer.read("turn/start").await;
        peer.ack(&next, "two").await;
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":0,"outputTokens":0}}}),
        )
        .await;
        peer.answer("a", "two", "answer").await;
        peer.done("a", "two").await;
    };
    let client = async {
        let mut req = request();
        let stage = req.conversation_id.unwrap();
        let answer = provider.generate_content(req.clone()).await.unwrap();
        assert!(answer.usage.is_none());
        req.messages.push(answer.to_assistant_message());
        req.tools = None;
        req.messages.extend(
            serde_json::from_value::<Vec<_>>(json!([
                {"role":"tool","tool_call_id":"c1","content":"output"},
                {"role":"user","content":"synthesize now"}
            ]))
            .unwrap(),
        );
        let answer = provider.generate_content(req).await.unwrap();
        assert_eq!(answer.content.as_deref(), Some("answer"));
        assert!(answer.usage.is_none());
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
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn synthesis_requires_progress_and_keeps_the_peak_on_bad_updates() {
    for (disabled_call, peak, last) in [
        (false, false, json!({"inputTokens":100,"outputTokens":10})),
        (true, false, json!({"inputTokens":100,"outputTokens":10})),
        (true, true, json!({"inputTokens":135,"outputTokens":15})),
        (true, true, json!({"inputTokens":"invalid"})),
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            let cancel = peer.read("turn/interrupt").await;
            peer.reply(&cancel, json!({})).await;
            peer.event(
                "a",
                "one",
                "turn/completed",
                json!({"turn":{"id":"one","status":"interrupted"}}),
            )
            .await;
            let next = peer.read("turn/start").await;
            peer.ack(&next, "two").await;
            if peak {
                peer.event(
                    "a",
                    "two",
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"total":{"inputTokens":130,"outputTokens":14}}}),
                )
                .await;
            }
            if disabled_call {
                let mut tool = call(json!("r2"), "c2");
                tool["params"]["turnId"] = json!("two");
                peer.send(tool).await;
                assert_eq!(peer.tool_reply().await["result"]["success"], false);
            }
            if peak {
                peer.event(
                    "a",
                    "two",
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"total":{"inputTokens":160,"outputTokens":20}}}),
                )
                .await;
            }
            peer.event(
                "a",
                "two",
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{"total":last}}),
            )
            .await;
            peer.answer("a", "two", "answer").await;
            peer.done("a", "two").await;
        };
        let client = async {
            let req = final_request(&provider).await;
            let stage = req.conversation_id.unwrap();
            let reply = provider.generate_content(req).await.unwrap();
            assert_eq!(reply.usage.map(|u| u.total_tokens), peak.then_some(70));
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
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn final_turn_synthesis_rejects_disabled_tools_inline_and_keeps_live_thread() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        tool_call(&mut peer).await;
        let cancel = peer.read("turn/interrupt").await;
        peer.reply(&cancel, json!({})).await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{"id":"one","status":"interrupted"}}),
        )
        .await;

        let next = peer.read("turn/start").await;
        assert_eq!(next["params"]["threadId"], "a");
        let prompt = next["params"]["input"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("tool-response"), "{prompt}");
        assert!(prompt.contains("TURN BUDGET EXHAUSTED"), "{prompt}");
        assert!(!prompt.contains("initial-question"), "{prompt}");
        peer.ack(&next, "two").await;
        // Model ignores the synthesis prompt and tries two parallel tool calls.
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":130,"outputTokens":14}}}),
        )
        .await;
        peer.send(json!({"method":"item/tool/call","id":"r2","params":{
            "threadId":"a","turnId":"two","callId":"c2","namespace":null,
            "tool":"git_show","arguments":{"object":"HEAD"}
        }}))
        .await;
        peer.send(json!({"method":"item/tool/call","id":"r3","params":{
            "threadId":"a","turnId":"two","callId":"c3","namespace":null,
            "tool":"git_show","arguments":{"object":"HEAD"}
        }}))
        .await;
        for expected_id in ["r2", "r3"] {
            let reply = peer.tool_reply().await;
            assert_eq!(reply["id"], expected_id);
            assert_eq!(reply["result"]["success"], false);
            assert!(
                reply["result"]["contentItems"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Tools are disabled")
            );
        }
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":160,"outputTokens":20}}}),
        )
        .await;
        peer.answer("a", "two", "bad-json").await;
        peer.done("a", "two").await;

        // A validation retry on the final turn also stays on thread "a".
        let retry = peer.read("turn/start").await;
        assert_eq!(retry["params"]["threadId"], "a");
        let retry_prompt = retry["params"]["input"][0]["text"].as_str().unwrap();
        assert!(retry_prompt.contains("fix-json"), "{retry_prompt}");
        assert!(!retry_prompt.contains("initial-question"), "{retry_prompt}");
        peer.ack(&retry, "three").await;
        peer.event(
            "a",
            "three",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":180,"outputTokens":25}}}),
        )
        .await;
        peer.answer("a", "three", "final").await;
        peer.done("a", "three").await;
    };
    let client = async {
        let mut req = final_request(&provider).await;
        let first = provider.generate_content(req.clone()).await.unwrap();
        assert_eq!(first.content.as_deref(), Some("bad-json"));
        let u = first.usage.as_ref().unwrap();
        assert_eq!(u.prompt_tokens, 60);
        assert_eq!(u.completion_tokens, 10);

        req.messages.push(first.to_assistant_message());
        req.messages.push(crate::ai::AiMessage {
            role: AiRole::User,
            content: Some("fix-json".into()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        });
        let second = provider.generate_content(req).await.unwrap();
        assert_eq!(second.content.as_deref(), Some("final"));
        let u2 = second.usage.as_ref().unwrap();
        assert_eq!(u2.prompt_tokens, 20);
        assert_eq!(u2.completion_tokens, 5);
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
    let records = usage_records(&log);
    assert_eq!(records.len(), 3);
    assert_eq!(records[1]["continued"], true);
    assert_eq!(records[1]["replay_reason"], Value::Null);
    assert_eq!(records[2]["continued"], true);
    assert_eq!(records[2]["replay_reason"], Value::Null);
}

#[tokio::test]
async fn repeated_disabled_tool_calls_interrupt_the_final_turn() {
    for early in [true, false] {
        disabled_call_limit(early).await;
    }
}

async fn disabled_call_limit(early: bool) {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.thread("a").await;
        tool_call(&mut peer).await;
        let cancel = peer.read("turn/interrupt").await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{"id":"one","status":"interrupted"}}),
        )
        .await;
        // The completion can arrive before the interrupt acknowledgement.
        peer.reply(&cancel, json!({})).await;

        let next = peer.read("turn/start").await;
        if !early {
            peer.ack(&next, "two").await;
        }
        // The last usage update belongs to this attempt but is not
        // in any call's snapshot.
        for i in 0..9 {
            peer.send(
                json!({"method":"item/tool/call","id":format!("r{i}"),"params":{
                    "threadId":"a","turnId":"two","callId":format!("c{i}"),"namespace":null,
                    "tool":"git_show","arguments":{"object":"HEAD"}
                }}),
            )
            .await;
        }
        peer.event(
            "a",
            "two",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":140,"outputTokens":15}}}),
        )
        .await;
        if early {
            // Overflow is known before dispatch. Interrupt immediately
            // once the acknowledgement identifies the turn.
            peer.ack(&next, "two").await;
        } else {
            for _ in 0..8 {
                let reply = peer.tool_reply().await;
                assert_eq!(reply["result"]["success"], false);
            }
        }
        let stop = peer.read("turn/interrupt").await;
        assert_eq!(stop["params"]["turnId"], "two");
        peer.reply(&stop, json!({})).await;
    };
    let client = async {
        let req = final_request(&provider).await;
        let err = provider.generate_content(req).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("repeatedly called tools after tools were disabled"),
            "{err:#}"
        );
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(client, serve)
    })
    .await
    .unwrap();
    let records = usage_records(&log);
    let final_turn = records.iter().find(|r| r["turn"] == "two").unwrap();
    assert_eq!(final_turn["input"], 40);
    assert_eq!(final_turn["output"], 5);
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
async fn shutdown_waits_for_a_directory_held_by_a_cancelled_blocking_task() {
    use futures_util::FutureExt;

    let stop = tokio::sync::watch::Sender::new(false);
    let dir = protocol::WorkingDir::create_with(&stop, tempdir)
        .await
        .unwrap();
    let path = dir.path.clone();
    let (release, blocked) = std::sync::mpsc::channel();
    let (started, ready) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(dir);
    });
    ready.await.unwrap();
    drop(worker);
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
    for case in ["interrupted", "unknown", "completed"] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.connect().await;
            peer.start("a", |r| r["approvalPolicy"] = json!("on-request"))
                .await;
            let start = peer.read("turn/start").await;
            tool_usage(&mut peer).await;
            peer.expect_rejection(&start).await;
            peer.done("a", "other").await;
            let done = case == "completed";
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
        assert!(error.to_string().contains("interaction"));
        let usage = usage_records(&log).pop().unwrap();
        assert_eq!(usage["input"], 140);
        assert_eq!(usage["last_call_input"], 33);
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
            && text.contains("please repair")
    );
    second.ack(&next, "two").await;
    second.answer("b", "two", "final").await;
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
async fn removing_tools_after_an_idle_answer_replays_the_full_prompt() {
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (mut req, mut peer) = tokio::join!(after_bad_json(&provider), async {
            let mut peer = server.thread("a").await;
            malformed_answer(&mut peer).await;
            peer
        });
        req.tools = None;
        let (result, (), ()) = tokio::join!(
            provider.generate_content(req),
            peer.expect_close_after_terminal(),
            replay(&server)
        );
        assert_eq!(result.unwrap().content.as_deref(), Some("final"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_or_regressed_final_usage_cannot_continue_a_tool_thread() {
    for regressed in [false, true] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer.tool_reply().await;
            if regressed {
                peer.event(
                    "a",
                    "one",
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"total":{"inputTokens":90,"outputTokens":9}}}),
                )
                .await;
            }
            peer.answer("a", "one", "finished").await;
            peer.done("a", "one").await;
        };
        let client = async {
            let req = follow_up(&provider).await;
            let stage = req.conversation_id.unwrap();
            let reply = provider.generate_content(req).await.unwrap();
            assert_eq!(reply.content.as_deref(), Some("finished"));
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
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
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
        peer.answer("a", "one", r#"{"verdict":"unfinished"#).await;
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
    assert!(reply.tool_calls.is_none());
    assert_eq!(reply.usage.unwrap().total_tokens, 110);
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
async fn assistant_text_is_never_dispatched_as_a_tool() {
    for tools in [true, false] {
        let (server, provider) = setup();
        let mut req = request();
        if !tools {
            req.tools = None;
        }
        let text = r#"{"content":"verdict","tool_calls":[{"id":"x","function_name":"git_show","arguments":{}}]}"#;
        let serve = async {
            let mut peer = server.connect().await;
            peer.start("a", |_| {}).await;
            let first = peer.read("turn/start").await;
            peer.ack(&first, "one").await;
            peer.answer("a", "one", text).await;
            peer.done("a", "one").await;
        };
        let (result, ()) = tokio::join!(provider.generate_content(req), serve);
        let reply = result.unwrap();
        assert_eq!(reply.content.as_deref(), Some(text));
        assert!(reply.tool_calls.is_none());
    }
}

#[tokio::test]
async fn unsolicited_tool_during_setup_fails_without_answering_it() {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.connect().await;
        let start = peer.read("thread/start").await;
        peer.send(call(start["id"].clone(), "c1")).await;
        assert!(!matches!(peer.0.next().await, Some(Ok(Message::Text(_)))));
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(provider.generate_content(request()), serve)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains("tool request outside a turn"));
}

#[tokio::test]
async fn rejected_tool_requests_interrupt_only_the_active_turn() {
    for case in [
        "threadId",
        "turnId",
        "tool",
        "namespace",
        "callId",
        "arguments",
        "no-id",
        "no-tools",
        "before-ack",
    ] {
        let (server, provider) = setup();
        let mut req = request();
        if case == "no-tools" {
            req.tools = None;
        }
        let serve = async {
            let mut peer = server.connect().await;
            peer.start("a", |_| {}).await;
            let first = peer.read("turn/start").await;
            let mut msg = call(json!(17), "c1");
            if case != "before-ack" {
                peer.ack(&first, "one").await;
            }
            match case {
                "no-tools" => (),
                "no-id" => {
                    msg.as_object_mut().unwrap().remove("id");
                }
                "before-ack" => msg["params"]["turnId"] = json!("other"),
                "callId" => msg["params"]["callId"] = json!(""),
                key => msg["params"][key] = json!("other"),
            }
            peer.send(msg).await;
            if case == "before-ack" {
                peer.ack(&first, "one").await;
            }
            let interrupt = peer.read("turn/interrupt").await;
            assert_eq!(interrupt["params"], json!({"threadId":"a","turnId":"one"}));
            peer.reply(&interrupt, json!({})).await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(req), serve)
        })
        .await
        .unwrap();
        assert!(result.is_err(), "{case}");
    }
}

#[tokio::test]
async fn repeated_request_and_call_ids_are_not_dispatched_again() {
    for repeat_request_id in [true, false] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let tool_id = tool_call(&mut peer).await;
            assert_eq!(peer.tool_reply().await["id"], tool_id);
            let duplicate = if repeat_request_id {
                call(tool_id, "c2")
            } else {
                call(json!("other"), "c1")
            };
            peer.send(duplicate).await;
            let interrupt = peer.read("turn/interrupt").await;
            peer.reply(&interrupt, json!({})).await;
        };
        let client = async {
            let req = follow_up(&provider).await;
            let error = provider.generate_content(req).await.unwrap_err();
            assert!(error.to_string().contains("repeated"));
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(client, serve)
        })
        .await
        .unwrap();
    }
}

async fn queue_tool_before_error(peer: &mut Peer) {
    let start = peer.read("turn/start").await;
    peer.event(
        "a",
        "one",
        "thread/tokenUsage/updated",
        json!({"tokenUsage":{"total":{"inputTokens":10,"outputTokens":1}}}),
    )
    .await;
    peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"a"}))
        .await;
    peer.send(call(json!(17), "c1")).await;
    tool_usage(peer).await;
    peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"bc"}))
        .await;
    peer.event(
        "a",
        "one",
        "error",
        json!({"willRetry":false,"error":{"message":"pending error"}}),
    )
    .await;
    peer.ack(&start, "one").await;
}

#[tokio::test]
async fn error_before_ack_holds_queued_tools_until_resolved() {
    for outcome in ["failed", "timeout", "retry"] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            queue_tool_before_error(&mut peer).await;
            match outcome {
                "timeout" => {
                    let stop = peer.read("turn/interrupt").await;
                    peer.reply(&stop, json!({})).await;
                }
                "retry" => {
                    peer.event("a", "one", "error", json!({"willRetry":true}))
                        .await;
                }
                _ => {
                    let turn =
                        json!({"id":"one","status":"failed","error":{"message":"final error"}});
                    peer.event("a", "one", "turn/completed", json!({"turn":turn}))
                        .await;
                }
            }
            peer
        };
        let (result, _peer) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let records = usage_records(&log);
        assert_eq!(records.len(), 1);
        if outcome == "retry" {
            let answer = result.unwrap();
            assert_eq!(answer.tool_calls.unwrap()[0].id, "c1");
            assert_eq!(records[0]["input"], 10);
            assert_eq!(records[0]["delta_count"], 1);
        } else {
            let expected = if outcome == "timeout" {
                "pending error"
            } else {
                "final error"
            };
            assert!(result.unwrap_err().to_string().contains(expected));
            assert_eq!(records[0]["input"], 140);
            let end = waits(&log, "turn").pop().unwrap();
            for record in [&end, &records[0]] {
                assert_eq!(record["delta_count"], 2);
                assert_eq!(record["delta_bytes"], 3);
            }
        }
    }
}

#[tokio::test]
async fn terminal_error_before_ack_takes_precedence_over_queued_tools() {
    let retry_after = crate::ai::DEFAULT_RETRY_AFTER;
    let failed = AiErrorClass::RateLimit { retry_after };
    let interrupted = AiErrorClass::Transient { retry_after };
    for (status, code, class, calls) in [
        ("failed", 429, failed, 1),
        ("interrupted", 503, interrupted, 1),
        ("failed", 429, failed, 2),
        ("interrupted", 503, interrupted, 3),
        ("completed", 429, AiErrorClass::Fatal, 1),
    ] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            let usage = |input, output| {
                json!({
                    "tokenUsage":{"total":{"inputTokens":input,"outputTokens":output}}
                })
            };
            peer.event("a", "one", "thread/tokenUsage/updated", usage(10, 1))
                .await;
            peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"é"}))
                .await;
            peer.send(call(json!(17), "c1")).await;
            peer.event("a", "one", "thread/tokenUsage/updated", usage(20, 3))
                .await;
            // The last total can be in progress, on the last queued call,
            // or on an earlier call followed by one without a usage update.
            for id in 2..=calls {
                peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"ab"}))
                    .await;
                peer.send(call(json!(id + 16), &format!("c{id}"))).await;
            }
            if calls == 3 {
                // A terminal error must not replace the queued peak with
                // a later, smaller total from the current step.
                peer.event("a", "one", "thread/tokenUsage/updated", usage(15, 2))
                    .await;
            }
            peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"!"}))
                .await;
            peer.send(json!({"method":"turn/completed","params":{
                "threadId":"a","turn":{"id":"one","status":status,"error":{"code":code}}
            }}))
            .await;
            peer.ack(&start, "one").await;
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert_eq!(classify_ai_error(&error), class, "{status}: {error:#}");
        assert_eq!(
            error.to_string().contains("unexpected Codex tool request"),
            status == "completed"
        );
        if status != "completed" {
            let records = usage_records(&log);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["input"], 20);
            assert_eq!(records[0]["output"], 3);
            let end = waits(&log, "turn").pop().unwrap();
            assert_eq!(end["wait_id"], records[0]["wait_id"]);
            for record in [&end, &records[0]] {
                assert_eq!(record["delta_count"], calls + 1);
                assert_eq!(record["delta_bytes"], 2 * calls + 1);
            }
        }
    }
}

#[tokio::test]
async fn queued_calls_snapshot_cumulative_usage_in_wire_order() {
    let (server, provider) = setup();
    let route = provider.routes.lock().unwrap()[0].clone();
    let attempt = || Attempt::new(&route, &request());
    timeout(Duration::from_secs(5), async {
        let daemon = provider.connector.resolve().await.unwrap();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let client = async {
            let mut reply = thread.unwrap().run("test".into(), attempt()).await;
            for (id, total) in [("a", 110), ("b", 0), ("c", 40)] {
                let (Some(Continuation::Tool(call)), response) = reply.unwrap() else {
                    panic!("expected tool call {id}");
                };
                let response = response.unwrap();
                assert_eq!(response.tool_calls.unwrap()[0].id, id);
                assert_eq!(response.usage.map(|u| u.total_tokens).unwrap_or(0), total);
                reply = call.resume("ok".into(), attempt()).await;
            }
            let response = reply.unwrap().1.unwrap();
            assert_eq!(response.usage.unwrap().total_tokens, 10);
            assert_eq!(response.content.as_deref(), Some("final"));
        };
        let serve = async {
            let start = peer.read("turn/start").await;
            for (id, input) in [("a", 100), ("b", 90), ("c", 140), ("", 150)] {
                peer.event(
                    "a",
                    "one",
                    "thread/tokenUsage/updated",
                    json!({
                        "tokenUsage":{"total":{"inputTokens":input,"outputTokens":10}}
                    }),
                )
                .await;
                if !id.is_empty() {
                    peer.send(call(json!(id), id)).await;
                }
            }
            peer.ack(&start, "one").await;
            for id in ["a", "b", "c"] {
                assert_eq!(peer.tool_reply().await["id"], id);
            }
            peer.answer("a", "one", "final").await;
            peer.done("a", "one").await;
        };
        tokio::join!(client, serve);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tool_wait_reduces_early_notifications_and_keeps_the_last_answer() {
    for large_frame in [false, true] {
        let (server, provider) = setup();
        timeout(Duration::from_secs(15), async {
            let queued = json!({"method":"item/agentMessage/delta","params":{
                "threadId":"a","turnId":"one","delta":"pending"
            }});
            let (req, mut peer) = tokio::join!(follow_up(&provider), async {
                let mut peer = server.thread("a").await;
                let start = peer.read("turn/start").await;
                peer.event(
                    "a",
                    "one",
                    "thread/tokenUsage/updated",
                    json!({
                        "tokenUsage":{"total":{"inputTokens":100,"outputTokens":10}}
                    }),
                )
                .await;
                peer.send(call(json!(17), "c1")).await;
                for _ in 0..if large_frame { 1 } else { 65 } {
                    peer.send(queued.clone()).await;
                }
                peer.ack(&start, "one").await;
                peer
            });

            let mut frame = json!({"method":"item/completed","params":{
                "threadId":"a","turnId":"one","item":{"type":"agentMessage","text":"final"}
            }})
            .to_string();
            if large_frame {
                frame.push_str(&" ".repeat(2 * 1024 * 1024));
            }
            peer.0.send(Message::text(frame)).await.unwrap();

            // Fence the queued answer before allowing the tool to resume.
            peer.0
                .send(Message::Ping(Default::default()))
                .await
                .unwrap();
            assert!(peer.0.next().await.unwrap().unwrap().is_pong());
            let (answer, ()) = tokio::join!(provider.generate_content(req), async {
                assert_eq!(peer.tool_reply().await["id"], 17);
                peer.done("a", "one").await;
            });
            assert_eq!(answer.unwrap().content.as_deref(), Some("final"));
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn failed_tool_reply_keeps_deltas_received_during_tool_execution() {
    use std::os::fd::AsFd;

    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        tool_usage(&mut peer).await;
        peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"é"}))
            .await;
        // Two queued calls and the live meter are all unbilled if the
        // socket fails before collect can dispatch the next call.
        peer.send(call(json!(17), "c2")).await;
        peer.event(
            "a",
            "one",
            "item/agentMessage/delta",
            json!({"delta":"abc"}),
        )
        .await;
        peer.send(call(json!(18), "c3")).await;
        peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"!"}))
            .await;
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
        // Fail the write, but keep the daemon's write half open so the
        // reader cannot observe EOF before the session resumes.
        let fd = peer.0.get_ref().as_fd().try_clone_to_owned().unwrap();
        std::os::unix::net::UnixStream::from(fd)
            .shutdown(std::net::Shutdown::Read)
            .unwrap();
        provider.generate_content(req).await.unwrap_err();
        let usage = usage_records(&log).pop().unwrap();
        assert_eq!(usage["input"], 40);
        assert_eq!(usage["last_call_input"], 33);
        let end = waits(&log, "turn").pop().unwrap();
        assert_eq!(end["state"], "error");
        assert_eq!(usage["wait_id"], end["wait_id"]);
        for record in [end, usage] {
            assert_eq!(record["delta_count"], 3);
            assert_eq!(record["delta_bytes"], 6);
        }
    })
    .await
    .unwrap();
}

async fn tool_usage(peer: &mut Peer) {
    peer.event(
        "a",
        "one",
        "thread/tokenUsage/updated",
        json!({"tokenUsage":{
            "total":{"inputTokens":140,"outputTokens":15,"cachedInputTokens":100},
            "last":{"inputTokens":33,"outputTokens":3}
        }}),
    )
    .await;
}

#[tokio::test]
async fn tool_failure_reaches_the_next_dispatch_with_unbilled_usage() {
    for status in ["failed", "interrupted", "timeout"] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        timeout(Duration::from_secs(5), async {
            let (req, mut peer) = tokio::join!(follow_up(&provider), async {
                let mut peer = server.thread("a").await;
                tool_call(&mut peer).await;
                peer
            });
            peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"é"}))
                .await;
            peer.send(call(json!(17), "c2")).await;
            tool_usage(&mut peer).await;
            if status != "interrupted" {
                // The last update can belong to a skipped parallel call.
                peer.send(call(json!(18), "c3")).await;
            }
            peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"ok"}))
                .await;
            let error = json!({"codexErrorInfo":"serverOverloaded","message":"busy during tool"});
            if status == "timeout" {
                peer.event(
                    "a",
                    "one",
                    "error",
                    json!({"willRetry":false,"error":error}),
                )
                .await;
                // The daemon never completes. Cleanup must not wait for c1.
                let interrupt = peer.read("turn/interrupt").await;
                peer.reply(&interrupt, json!({})).await;
            } else {
                peer.event(
                    "a",
                    "one",
                    "turn/completed",
                    json!({"turn":{"id":"one","status":status,"error":error}}),
                )
                .await;
            }
            // Wait for the actor to exit before handing back the tool result.
            assert!(matches!(
                peer.0.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
            let error = provider.generate_content(req).await.unwrap_err();
            assert!(error.to_string().contains("busy during tool"), "{error:#}");
            let records = usage_records(&log);
            assert_eq!(records.len(), 2);
            assert_eq!(records[1]["thread"], "a");
            assert_eq!(records[1]["turn"], "one");
            assert_eq!(records[1]["outcome"], "error");
            assert_eq!(records[1]["input"], 40, "{status}");
            assert_eq!(records[1]["output"], 5);
            assert_eq!(records[1]["cached_input"], 20);
            assert_eq!(records[1]["last_call_input"], 33);
            assert_eq!(records[1]["delta_count"], 2);
            assert_eq!(records[1]["delta_bytes"], 4);
            assert!(matches!(
                classify_ai_error(&error),
                AiErrorClass::Transient { .. }
            ));
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn cyber_refusal_during_tool_wait_falls_back_with_undelivered_tool_result() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup_with(json!({
        "effort":"medium",
        "fallbacks":[{"model":"alternate","effort":"high","cyber_access_program":"daybreak_blue"}]
    }));
    timeout(Duration::from_secs(5), async {
        let (mut req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        tool_usage(&mut peer).await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{
                "id":"one","status":"failed",
                "error":{"codexErrorInfo":"cyberPolicy","message":"refused during tool"}
            }}),
        )
        .await;
        // Let the actor park the live thread before the stage hands back the tool result.
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());

        let serve = async {
            peer.switch_route("a", "alternate", "high").await;
            let next = peer.read("turn/start").await;
            assert_eq!(next["params"]["cyberAccessProgram"], "daybreakBlue");
            let prompt = next["params"]["input"][0]["text"].as_str().unwrap();
            assert!(prompt.contains("<tool_result id=\"c1\">"), "{prompt}");
            assert!(prompt.contains("tool-response"), "{prompt}");
            assert!(
                prompt.contains("previous turn did not complete"),
                "{prompt}"
            );
            assert!(!prompt.contains("initial-question"), "{prompt}");
            peer.ack(&next, "two").await;
            peer.event(
                "a",
                "two",
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{"total":{"inputTokens":170,"outputTokens":20}}}),
            )
            .await;
            peer.answer("a", "two", "recovered").await;
            peer.done("a", "two").await;

            // Next logical turn restores the primary route on the same thread.
            peer.switch_route("a", "test", "medium").await;
            let third = peer.read("turn/start").await;
            assert_eq!(third["params"]["threadId"], "a");
            let prompt = third["params"]["input"][0]["text"].as_str().unwrap();
            assert!(prompt.contains("follow up") && !prompt.contains("recovered"));
            peer.ack(&third, "three").await;
            peer.answer("a", "three", "primary again").await;
            peer.done("a", "three").await;
        };
        let client = async {
            let reply = provider.generate_content(req.clone()).await.unwrap();
            assert_eq!(reply.content.as_deref(), Some("recovered"));
            assert_eq!(provider.response_model(&req), "alternate");
            let total = reply.usage.as_ref().unwrap();
            assert_eq!(total.prompt_tokens, 70);
            assert_eq!(total.completion_tokens, 10);

            req.messages.push(reply.to_assistant_message());
            req.messages.push(
                serde_json::from_value(json!({"role":"user","content":"follow up"})).unwrap(),
            );
            let next = provider.generate_content(req).await.unwrap();
            assert_eq!(next.content.as_deref(), Some("primary again"));
        };
        tokio::join!(client, serve);

        let records = usage_records(&log);
        assert_eq!(records.len(), 4);
        assert_eq!(records[1]["model"], "test");
        assert_eq!(records[1]["outcome"], "error");
        assert_eq!(records[1]["input"], 40);
        assert_eq!(records[1]["output"], 5);
        assert_eq!(records[2]["model"], "alternate");
        assert_eq!(records[2]["outcome"], "ok");
        assert_eq!(records[2]["input"], 30);
        assert_eq!(records[2]["output"], 5);
        assert_eq!(records[3]["model"], "test");
        assert_eq!(records[3]["outcome"], "ok");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cyber_refusal_during_tool_wait_without_fallback_closes_thread() {
    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        tool_usage(&mut peer).await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{
                "id":"one","status":"failed",
                "error":{"codexErrorInfo":"cyberPolicy","message":"refused during tool"}
            }}),
        )
        .await;
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        let error = provider.generate_content(req).await.unwrap_err();
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
        assert!(format!("{error:#}").contains("no further configured Codex fallback"));
        let records = usage_records(&log);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["outcome"], "error");
        assert_eq!(records[1]["input"], 40);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn implicit_cyber_refusal_during_tool_wait_does_not_fall_back() {
    let (server, provider) = setup_with(json!({
        "effort":"medium", "fallbacks":[{"model":"alternate","effort":"high"}]
    }));
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        peer.event(
            "a",
            "one",
            "error",
            json!({"willRetry":false,"error":{"codexErrorInfo":"cyberPolicy","message":"notice"}}),
        )
        .await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{"id":"one","status":"failed"}}),
        )
        .await;
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        let error = provider.generate_content(req).await.unwrap_err();
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
        assert!(format!("{error:#}").contains("notice"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn buffered_cyber_refusal_during_tool_wait_beats_tool_result() {
    use futures_util::FutureExt;

    let ((_log, _guard, _other), stream) = capture_slow_trace();
    timeout(Duration::from_secs(5), async {
        let (thread, mut peer, mut attempt, route) = stream_thread().await;
        attempt.has_next_route = true;
        let (reply, _) = tokio::join!(
            thread.run("original-system".into(), attempt),
            tool_call(&mut peer)
        );
        let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
            panic!("expected a tool request");
        };
        // Hold the turn actor inside the trace writer while turn/completed is
        // already buffered on the socket, so both read_payload() and resume
        // are immediately ready when tool_wait_step() resumes.
        peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"é"}))
            .await;
        peer.event(
            "a",
            "one",
            "turn/completed",
            json!({"turn":{
                "id":"one","status":"failed",
                "error":{"codexErrorInfo":"cyberPolicy","message":"buffered refusal"}
            }}),
        )
        .await;
        stream.writing.await.unwrap();
        let mut next_attempt = Attempt::new(&route, &request());
        next_attempt.has_next_route = true;
        let mut resumed = Box::pin(waiting.resume("tool-response".into(), next_attempt));
        assert!(resumed.as_mut().now_or_never().is_none());
        stream.release.send(()).unwrap();

        let (idle, result) = resumed.await.unwrap();
        assert!(matches!(idle, Some(Continuation::Idle(_))));
        let err = result.unwrap_err();
        let rejection = err
            .downcast_ref::<super::super::RouteRejection>()
            .expect("expected RouteRejection");
        assert!(rejection.undelivered_tool);
        // The daemon must not receive a late tool result after turn/completed.
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn buffered_burst_before_cyber_refusal_during_tool_wait_beats_tool_result() {
    use futures_util::FutureExt;

    let ((_log, _guard, _other), stream) = capture_slow_trace();
    timeout(Duration::from_secs(5), async {
        let (thread, mut peer, mut attempt, route) = stream_thread().await;
        attempt.has_next_route = true;
        let (reply, _) = tokio::join!(
            thread.run("original-system".into(), attempt),
            tool_call(&mut peer)
        );
        let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
            panic!("expected a tool request");
        };
        // Flush a first traced delta (to pause the actor after reading the
        // burst into tungstenite's buffer) followed by >128 untraced frames
        // (other-thread broadcasts and pings) and the cyberPolicy refusal.
        let gate = json!({
            "method": "item/agentMessage/delta",
            "params": {"threadId": "a", "turnId": "one", "delta": "é"}
        })
        .to_string();
        // Pad broadcasts so draining >128 frames forces multiple kernel socket
        // refills across cooperative budget boundaries while resume is ready.
        let pad = "x".repeat(120);
        let broadcast = json!({
            "method": "item/agentMessage/delta",
            "params": {"threadId": "other", "turnId": "other", "delta": pad}
        })
        .to_string();
        let refusal = json!({
            "method": "turn/completed",
            "params": {
                "threadId": "a",
                "turn": {
                    "id": "one",
                    "status": "failed",
                    "error": {"codexErrorInfo": "cyberPolicy", "message": "burst refusal"}
                }
            }
        })
        .to_string();
        peer.0.feed(Message::text(gate)).await.unwrap();
        for _ in 0..130 {
            peer.0.feed(Message::text(broadcast.clone())).await.unwrap();
            peer.0
                .feed(Message::Ping(Default::default()))
                .await
                .unwrap();
        }
        peer.0.feed(Message::text(refusal)).await.unwrap();
        peer.0.flush().await.unwrap();

        stream.writing.await.unwrap();
        let mut next_attempt = Attempt::new(&route, &request());
        next_attempt.has_next_route = true;
        let mut resumed = Box::pin(waiting.resume("tool-response".into(), next_attempt));
        assert!(resumed.as_mut().now_or_never().is_none());
        stream.release.send(()).unwrap();

        let (idle, result) = resumed.await.unwrap();
        assert!(matches!(idle, Some(Continuation::Idle(_))));
        let err = result.unwrap_err();
        let rejection = err
            .downcast_ref::<super::super::RouteRejection>()
            .expect("expected RouteRejection");
        assert!(rejection.undelivered_tool);
        // Drain pong responses from the burst pings and confirm no late tool
        // result was sent after turn/completed.
        peer.0
            .send(Message::Ping(b"sentinel".to_vec().into()))
            .await
            .unwrap();
        loop {
            match peer.0.next().await.unwrap().unwrap() {
                Message::Pong(data) if data.as_ref() == b"sentinel" => break,
                Message::Pong(_) => continue,
                other => panic!("unexpected frame after buffered refusal: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retry_during_tool_wait_clears_the_error_deadline() {
    let (server, provider) = setup();
    timeout(Duration::from_secs(10), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        for retry in [false, true] {
            peer.event(
                "a",
                "one",
                "error",
                json!({"willRetry":retry,"error":{"message":"busy"}}),
            )
            .await;
        }
        // Fence both notifications, then outlast the original cleanup window.
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::resume();
        let (answer, ()) = tokio::join!(provider.generate_content(req), async {
            peer.tool_reply().await;
            peer.answer("a", "one", "recovered").await;
            peer.done("a", "one").await;
        });
        assert_eq!(answer.unwrap().content.as_deref(), Some("recovered"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn queued_tool_resume_waits_for_interrupt_on_shutdown() {
    use futures_util::FutureExt;

    let (log, _guard, _other) = capture_log();
    let (server, provider) = setup();
    let stop = tokio::sync::watch::Sender::new(false);
    timeout(Duration::from_secs(5), async {
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let (reply, _) = tokio::join!(
            thread.unwrap().run_until(
                "original-system".into(),
                Attempt::new(&route, &request()),
                stop.subscribe(),
            ),
            tool_call(&mut peer)
        );
        let (Some(Continuation::Tool(waiting)), _) = reply.unwrap() else {
            panic!("expected a tool request");
        };

        peer.event("a", "one", "item/agentMessage/delta", json!({"delta":"hi"}))
            .await;
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());

        // Queue the dispatch and signal shutdown before yielding to the
        // actor. Its biased select must handle shutdown first.
        let resumed = waiting.resume("result".into(), Attempt::new(&route, &request()));
        tokio::pin!(resumed);
        assert!(resumed.as_mut().now_or_never().is_none());
        stop.send(true).unwrap();
        let interrupt = peer.read("turn/interrupt").await;
        assert!(resumed.as_mut().now_or_never().is_none());
        tool_usage(&mut peer).await;
        peer.reply(&interrupt, json!({})).await;
        let (_, result) = resumed.await.unwrap();
        let error = result.err().unwrap();
        assert!(error.to_string().contains("shutting down"), "{error:#}");
        let records = usage_records(&log);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["input"], 40);
        assert_eq!(records[1]["last_call_input"], 33);
        assert_eq!(records[1]["delta_count"], 1);
        assert_eq!(records[1]["delta_bytes"], 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interactive_request_during_a_tool_cannot_replay_the_turn() {
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(follow_up(&provider), async {
            let mut peer = server.thread("a").await;
            tool_call(&mut peer).await;
            peer
        });
        peer.expect_rejection(&json!({"id":19})).await;
        let interrupt = peer.read("turn/interrupt").await;
        assert_eq!(interrupt["params"]["turnId"], "one");
        peer.reply(&interrupt, json!({})).await;
        let error = provider.generate_content(req).await.unwrap_err();
        assert!(
            error.to_string().contains("requested client interaction"),
            "{error:#}"
        );
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
    })
    .await
    .unwrap();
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
    for tools in [true, false] {
        check_json_retry(tools).await;
    }
}

async fn check_json_retry(tools: bool) {
    let (server, provider) = setup();
    let serve = async {
        let mut peer = server.connect().await;
        peer.start("a", |_| {}).await;
        let first = peer.read("turn/start").await;
        let prompt = first["params"]["input"][0]["text"].as_str().unwrap();
        assert!(!prompt.contains("git_show"));
        assert!(prompt.contains("RESPONSE FORMAT"));
        assert!(prompt.contains("review_verdict"));
        peer.ack(&first, "one").await;
        peer.answer(
            "a",
            "one",
            if tools {
                r#"{"tool_calls":[{"id":"x","function_name":"git_show","arguments":{}}]}trailing"#
            } else {
                r#"{"verdict":"unfinished"#
            },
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
        assert!(!prompt.contains("RESPONSE FORMAT"));
        peer.ack(&second, "two").await;
        peer.answer("a", "two", "final").await;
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
        if !tools {
            req.tools = None;
        }
        req.response_format = Some(crate::ai::AiResponseFormat::Json {
            schema: Some(
                json!({"type":"object","properties":{"review_verdict":{"type":"string"}}}),
            ),
        });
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
    for (system, text) in [
        (Some("original-system"), "initial-question".to_owned()),
        (None, "a".repeat(900_000)),
        (Some(""), "🦀".repeat(300_000)),
    ] {
        let (server, provider) = setup();
        let mut req = request();
        req.system = system.map(str::to_owned);
        req.messages[0].content = Some(text);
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
}

#[tokio::test]
async fn shutdown_drains_parked_threads_before_expiry() {
    let (server, provider) = setup();
    let stop = tokio::sync::watch::Sender::new(false);
    timeout(Duration::from_secs(5), async {
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let mut cwd = PathBuf::new();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            async {
                let mut peer = server.connect().await;
                peer.start("a", |r| cwd = PathBuf::from(r["cwd"].as_str().unwrap()))
                    .await;
                peer
            }
        );
        let stage = Uuid::new_v4();
        daemon.park(
            Pending {
                stage,
                known: 1,
                key: [0; 32],
                tools_key: None,
                kind: PendingKind::Answer(0),
                expires: Instant::now(),
                thread: Continuation::Idle(thread.unwrap().park()),
            },
            stop.subscribe(),
        );
        tokio::task::yield_now().await;
        assert!(tokio::fs::try_exists(&cwd).await.unwrap());
        protocol::drain(&stop).await;
        assert!(daemon.take(stage).is_none());
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        while tokio::fs::try_exists(&cwd).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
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
        assert!(tokio::fs::try_exists(&cwd).await.unwrap());
        tool_call(&mut peer).await;
        (peer, cwd)
    };
    let (req, (mut peer, cwd)) = timeout(Duration::from_secs(5), async {
        tokio::join!(follow_up(&provider), serve)
    })
    .await
    .unwrap();

    tokio::time::pause();
    tokio::time::advance(RETAIN).await;
    // Auto-advancing a paused clock can expire the read timeout before
    // the OS has delivered EOF on the real Unix socket.
    tokio::time::resume();
    let interrupt = timeout(Duration::from_secs(5), peer.read("turn/interrupt"))
        .await
        .unwrap();
    assert_eq!(interrupt["params"], json!({"threadId":"a","turnId":"one"}));
    peer.reply(&interrupt, json!({})).await;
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
    assert_eq!(
        plain.cache_identity(),
        configured(json!({})).cache_identity()
    );
    let default = configured(json!({"effort":"medium"}));
    let running_only = configured(json!({"effort":"medium","auto_start":false}));
    assert!(plain.connector.auto_start && default.connector.auto_start);
    assert!(!running_only.connector.auto_start);
    assert!(
        plain
            .cache_identity()
            .contains("transport=daemon-hybrid-tools-v1")
    );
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

#[tokio::test]
async fn explicit_route_misses_load_the_catalog_before_admission() {
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;
    use tokio::sync::Semaphore;

    let (server, mut provider) = setup_with(json!({"cyber_access_program":"standard"}));
    provider.prepared.take();
    let provider = ConcurrencyLimitedProvider::new(Arc::new(provider), Arc::new(Semaphore::new(0)));
    tokio::select! {
        result = provider.generate_content(request()) => panic!("unexpected dispatch: {result:?}"),
        _ = server.catalog(json!({"data":[]})) => (),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("catalog blocked on admission"),
    }
}

#[cfg(feature = "cache")]
#[tokio::test]
async fn cached_explicit_tier_reply_does_not_require_a_running_daemon() {
    use crate::ai::cache::CachingAiProvider;

    let dir = tempdir().unwrap();
    let path = dir.path().join("responses.db");
    let path = path.to_str().unwrap();
    let options = json!({
        "effort":"medium", "cyber_access_program":"standard",
        "fallbacks":[{"model":"alternate","effort":"high","cyber_access_program":"standard"}]
    });
    let (server, mut provider) = setup_with(options.clone());
    provider.prepared.take();
    let cached = CachingAiProvider::new(Arc::new(provider), path, 30)
        .await
        .unwrap();
    async fn run(provider: &CachingAiProvider) -> AiResponse {
        provider
            .generate_content(follow_up(provider).await)
            .await
            .unwrap()
    }
    let serve = async {
        server
            .catalog(json!({"data":[
                {"model":"test","defaultReasoningEffort":"high"},
                {"model":"alternate","defaultReasoningEffort":"low"}
            ]}))
            .await;
        let mut peer = server.connect().await;
        peer.start("a", |_| {}).await;
        let tool_id = tool_call(&mut peer).await;
        assert_eq!(peer.tool_reply().await["id"], tool_id);
        peer.answer("a", "one", "final").await;
        peer.done("a", "one").await;
    };
    let (first, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(run(&cached), serve)
    })
    .await
    .unwrap();
    assert_eq!(first.content.as_deref(), Some("final"));
    drop(cached);

    let mut offline = configured(options);
    offline.prepared.take();
    offline.connector.binary = dir.path().join("unavailable");
    let offline = Arc::new(offline);
    let replay = CachingAiProvider::new(offline.clone(), path, 30)
        .await
        .unwrap();
    let hit = run(&replay).await;
    assert_eq!(hit.content.as_deref(), Some("final"));
    assert!(offline.prepared.get().is_none());
    assert!(matches!(
        *offline.connector.state.lock().await,
        Discovery::Empty
    ));
}

#[tokio::test]
async fn isolated_threads_declare_only_the_requested_tools() {
    for tools in [false, true] {
        let (server, provider) = setup();
        let mut req = request();
        if !tools {
            req.tools = None;
        }
        let serve = async {
            let mut peer = server.connect().await;
            let start = peer.read("thread/start").await;
            let p = &start["params"];
            assert_no_review_input(&start);
            assert_eq!(p["isolatedDynamicTools"], true);
            assert_eq!(
                p["dynamicTools"],
                if tools {
                    json!([{
                        "name":"git_show", "type":"function", "description":"show",
                        "outputSchema": null,
                        "inputSchema":{"type":"object","properties":{"object":{"type":"string"}}}
                    }])
                } else {
                    json!([])
                }
            );
            peer.send(json!({"id":start["id"],"error":{"code":429}}))
                .await;
        };
        let (result, ()) = tokio::join!(provider.generate_content(req), serve);
        assert!(matches!(
            classify_ai_error(&result.unwrap_err()),
            AiErrorClass::RateLimit { .. }
        ));
    }
}

#[tokio::test]
async fn malformed_default_effort_cannot_trigger_compatibility_mode() {
    for effort in [json!(" "), json!(false), json!({})] {
        let (server, provider) = setup_with(json!({"auto_start": false}));
        let serve = async {
            let mut peer = server.connect().await;
            peer.start_route("probe", "test", None, |reply| {
                reply
                    .as_object_mut()
                    .unwrap()
                    .remove("isolatedDynamicTools");
                reply["reasoningEffort"] = effort;
            })
            .await;
            assert!(matches!(
                peer.0.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("invalid Codex reasoning effort"));
    }
}

#[tokio::test]
async fn denied_or_malformed_isolation_stops_before_sending_input() {
    for confirmation in [json!(false), Value::Null, json!("true")] {
        let (server, provider) = setup();
        let mut req = request();
        if confirmation.is_null() {
            // Reject malformed replies before even a long prompt's first injection.
            req.tools = None;
            req.system = Some("original-system".repeat(80_000));
        }
        let serve = async {
            let mut peer = server.connect().await;
            peer.start("a", |reply| {
                reply["isolatedDynamicTools"] = confirmation;
            })
            .await;
            if let Some(Ok(frame)) = peer.0.next().await {
                assert!(
                    frame.is_close(),
                    "unexpected RPC after unconfirmed isolation"
                );
            }
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.generate_content(req), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        assert_eq!(classify_ai_error(&error), AiErrorClass::Fatal);
        assert!(format!("{error:#}").contains("upgrade Codex and restart the daemon"));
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
    // Different cold prefixes can still open independent threads at once.
    req2.system = Some("different".repeat(8192));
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
    for edit in [
        "history",
        "system",
        "tools",
        "schema",
        "description",
        "stage",
        "reply",
        "call_id",
    ] {
        let (server, provider) = setup();
        let client = async {
            let mut req = follow_up(&provider).await;
            match edit {
                "history" => req.messages[0].content = Some("updated-question".into()),
                "system" => req.system = Some("updated-system".into()),
                "tools" => req.tools = None,
                "schema" => {
                    req.tools.as_mut().unwrap()[0].parameters["required"] = json!(["object"]);
                }
                "description" => req.tools.as_mut().unwrap()[0].description.push_str(" HEAD"),
                "stage" => req.conversation_id = Some(Uuid::new_v4()),
                "reply" => req.messages[1].content = Some("different-answer".into()),
                "call_id" => req.messages[2].tool_call_id = Some("other".into()),
                _ => unreachable!(),
            }
            provider.generate_content(req).await.unwrap();
        };
        let serve = async {
            let mut first = server.thread("a").await;
            tool_call(&mut first).await;
            if edit != "stage" {
                let cancel = first.read("turn/interrupt").await;
                assert_eq!(cancel["params"]["turnId"], "one");
                first.reply(&cancel, json!({})).await;
            }
            let mut second = server.connect().await;
            second.start("b", |_| {}).await;
            let next = second.read("turn/start").await;
            let prompt = next["params"]["input"][0]["text"].as_str().unwrap();
            assert!(prompt.contains("<system>"));
            assert!(prompt.contains("<assistant>"));
            assert!(prompt.contains("tool-response"));
            assert!(!prompt.contains("<available_tools>"));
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
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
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
    let (log, _guard, _other) = capture_log();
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
        for (turn, input) in [("my-turn", 11), ("stale", 99)] {
            peer.event(
                "thread",
                turn,
                "thread/tokenUsage/updated",
                json!({"tokenUsage":{"total":{"inputTokens":input,"outputTokens":1}}}),
            )
            .await;
        }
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
        let records = usage_records(&log);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["input"], 11);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelled_turn_reports_partial_usage_after_its_caller_exits() {
    let (server, provider) = setup();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    timeout(Duration::from_secs(5), async {
        let pending = tokio::spawn(crate::ai::FAILED_USAGE.scope(
            Arc::new(move |model, usage| tx.send((model, usage)).unwrap()),
            async move { provider.generate_content(request()).await },
        ));
        let mut peer = server.thread("a").await;
        let start = peer.read("turn/start").await;
        peer.ack(&start, "one").await;
        peer.event(
            "a",
            "one",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{
                "inputTokens":12, "cachedInputTokens":9, "outputTokens":2
            }}}),
        )
        .await;
        // The pong confirms that the usage update reached the turn task.
        peer.0.send(Message::Ping(vec![1].into())).await.unwrap();
        assert!(matches!(peer.0.next().await, Some(Ok(Message::Pong(_)))));
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        let stop = peer.read("turn/interrupt").await;
        peer.reply(&stop, json!({})).await;

        let (model, usage) = rx.recv().await.expect("missing cancelled turn usage");
        assert_eq!(model, "test");
        assert_eq!(usage.total_tokens, 14);
        assert_eq!(usage.uncached_tokens(), 5);
        assert!(rx.recv().await.is_none());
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
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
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
            "interrupted" | "completed" | "completed_during_interrupt"
        ) {
            assert!(
                matches!(classify_ai_error(&err), AiErrorClass::Transient { .. }),
                "{case}: {err:#}"
            );
        } else if case == "buffered" {
            assert_eq!(classify_ai_error(&err), AiErrorClass::Fatal);
            assert!(err.to_string().contains("no final answer"), "{err:#}");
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
        let mut peer = server.connect().await;
        peer.start("a", |_| {}).await;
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
async fn large_and_many_answers_complete_the_active_turn() {
    for case in ["count", "text", "delta", "frame"] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            let start = peer.read("turn/start").await;
            peer.ack(&start, "one").await;
            if case == "count" {
                for _ in 0..1025 {
                    peer.answer("a", "one", "").await;
                }
            } else if case == "frame" {
                peer.answer("a", "one", &"a".repeat(8 * 1024 * 1024 + 1))
                    .await;
            } else {
                let text = "a".repeat(1024 * 1024);
                for _ in 0..8 {
                    peer.answer("a", "one", &text).await;
                }
                if case == "delta" {
                    peer.send(json!({"method":"item/agentMessage/delta","params":{
                        "threadId":"a","turnId":"one","delta":"x"
                    }}))
                    .await;
                }
            }
            peer.answer("a", "one", "final").await;
            peer.done("a", "one").await;
        };
        let (result, ()) = timeout(Duration::from_secs(30), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap().content.as_deref(), Some("final"), "{case}");
    }
}

#[tokio::test]
async fn startup_replays_large_notification_backlogs() {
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
            peer.done("a", "one").await;
        };
        let (result, ()) = timeout(Duration::from_secs(15), async {
            tokio::join!(provider.generate_content(request()), serve)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap().content.as_deref(), Some("discarded"));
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
        "active",
        "systemError",
        "closed",
        "settings",
        "agent-item",
        "other-turn-tool-item",
        "request",
        "missing-id",
        "unknown",
    ] {
        let (server, provider) = setup();
        let serve = async {
            let mut peer = server.thread("a").await;
            malformed_answer(&mut peer).await;
            match close {
                "disconnect" => return None,
                "close" => peer.0.close(None).await.unwrap(),
                "half-close" => peer.0.get_mut().shutdown().await.unwrap(),
                _ => peer.send(match close {
                    "closed" => json!({"method":"thread/closed","params":{"threadId":"a"}}),
                    "settings" => json!({"method":"thread/settings/updated","params":{"threadId":"a"}}),
                    "agent-item" => json!({"method":"item/completed","params":{
                        "threadId":"a","turnId":"one","item":{"type":"agentMessage","id":"m1"}
                    }}),
                    "other-turn-tool-item" => json!({"method":"item/completed","params":{
                        "threadId":"a","turnId":"other","item":{"type":"dynamicToolCall","id":"c1"}
                    }}),
                    "request" => json!({"id": 5, "method":"thread/closed","params":{"threadId":"b"}}),
                    "missing-id" => json!({"method":"thread/status/changed","params":{"status":{"type":"idle"}}}),
                    "unknown" => json!({"method":"unknown","params":{"threadId":"b"}}),
                    _ => json!({"method":"thread/status/changed","params":{
                        "threadId":"a","status":{"type":close}
                    }}),
                }).await,
            }
            // The daemon can still read from a half-closed socket.
            Some(peer)
        };
        timeout(Duration::from_secs(5), async {
            let (req, _old_peer) = tokio::join!(after_bad_json(&provider), serve);
            let (answer, ()) = tokio::join!(provider.generate_content(req), replay(&server));
            assert_eq!(answer.unwrap().usage.unwrap().total_tokens, 74);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn parked_socket_handoff_traces_pre_reclaim_not_idle_frame() {
    let (log, _guard, _other) = capture_log_with("warn,sashiko::ai::wait=debug");
    let conversation = Uuid::new_v4();
    timeout(Duration::from_secs(5), async {
        let (server, provider) = setup();
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let parked = thread.unwrap().park();
        peer.send(json!({
            "method": "item/completed",
            "params": {"threadId": "a", "turnId": "other", "item": {"type": "dynamicToolCall"}}
        }))
        .await;
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        let result = parked.resume(&route, true, Some(conversation)).await;
        assert_eq!(result.err(), Some("socket_not_idle"));
    })
    .await
    .unwrap();
    let events: Vec<Value> = fs::read_to_string(log.path())
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once("socket_handoff "))
        .map(|(_, record)| serde_json::from_str(record).unwrap())
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["conversation"], json!(conversation));
    assert_eq!(events[0]["thread"], "a");
    assert_eq!(events[0]["outcome"], "socket_not_idle");
    assert_eq!(events[0]["phase"], "reader_reclaim");
    assert_eq!(events[0]["other_frames"], 1);
    assert_eq!(events[0]["last_frame"], "item/completed");
}

#[tokio::test]
async fn parked_socket_probe_progresses_while_other_stages_occupy_the_caller() {
    use futures_util::FutureExt;

    let (server, provider) = setup();
    let daemon = provider.connector.resolve().await.unwrap();
    let route = provider.routes.lock().unwrap()[0].clone();
    let (thread, mut peer) = tokio::join!(
        Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
        server.thread("a")
    );
    let parked = thread.unwrap().park();
    let mut resume = Box::pin(parked.resume(&route, true, None));
    // A sibling future in the same review can occupy the caller after
    // this poll. The daemon must still get the probe and answer it.
    assert!(resume.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(2), async {
        assert!(peer.0.next().await.unwrap().unwrap().is_ping());
        peer.0.flush().await.unwrap();
    })
    .await
    .expect("the reader needed another poll of the review future");
    assert!(resume.await.is_ok());
}

#[tokio::test]
async fn cancelling_parked_socket_probe_releases_the_socket() {
    use futures_util::FutureExt;
    use tokio::io::AsyncReadExt;

    let (server, provider) = setup();
    let daemon = provider.connector.resolve().await.unwrap();
    let route = provider.routes.lock().unwrap()[0].clone();
    let (thread, mut peer) = tokio::join!(
        Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
        server.thread("a")
    );
    let mut resume = Box::pin(thread.unwrap().park().resume(&route, true, None));
    assert!(resume.as_mut().now_or_never().is_none());
    // Do not flush Tungstenite's automatic pong after reading the ping.
    let ping = timeout(Duration::from_secs(2), peer.0.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(ping.is_ping());
    drop(resume);
    let read = timeout(Duration::from_millis(500), peer.0.get_mut().read_u8())
        .await
        .expect("reader was detached until the probe deadline");
    assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn parked_socket_handoff_bounds_partial_frames() {
    use tokio::io::AsyncWriteExt;

    let (log, _guard, _other) = capture_log_with("warn,sashiko::ai::wait=debug");
    let conversation = Uuid::new_v4();
    timeout(Duration::from_secs(5), async {
        let (server, provider) = setup();
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let parked = thread.unwrap().park();
        // Fence the broadcast with a ping. The parked reader must process
        // it before reclaim, with the next header in the same socket write.
        let event = br#"{"method":"thread/closed","params":{"threadId":"b"}}"#;
        let mut frames = vec![0x81, event.len() as u8];
        frames.extend_from_slice(event);
        frames.extend_from_slice(&[0x89, 1, 42, 0x81, 125]);
        peer.0.get_mut().write_all(&frames).await.unwrap();
        assert_eq!(
            peer.0.next().await.unwrap().unwrap(),
            Message::Pong(vec![42].into())
        );

        // Answer the probe. Its pong cannot complete the 125-byte frame
        // left in the decoder, so the handoff must still time out.
        let (result, ()) = tokio::join!(parked.resume(&route, true, Some(conversation)), async {
            assert!(peer.0.next().await.unwrap().unwrap().is_ping());
            peer.0.flush().await.unwrap();
        });
        assert_eq!(result.err(), Some("socket_timeout"));
    })
    .await
    .unwrap();
    let events: Vec<Value> = fs::read_to_string(log.path())
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once("socket_handoff "))
        .map(|(_, record)| serde_json::from_str(record).unwrap())
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["conversation"], json!(conversation));
    assert_eq!(events[0]["outcome"], "socket_timeout");
    assert_eq!(events[0]["phase"], "pong_wait");
    assert!(events[0]["reclaimed_ms"].is_number());
    assert!(events[0]["ping_sent_ms"].is_number());
    assert!(events[0]["pong_received_ms"].is_null());
    assert!(events[0]["polls"].as_u64().unwrap() > 1);
}

#[tokio::test]
async fn parked_socket_handoff_traces_matching_pong() {
    let (log, _guard, _other) = capture_log_with("warn,sashiko::ai::wait=debug");
    let conversation = Uuid::new_v4();
    timeout(Duration::from_secs(5), async {
        let (server, provider) = setup();
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        let parked = thread.unwrap().park();
        let (result, ()) = tokio::join!(parked.resume(&route, true, Some(conversation)), async {
            let ping = peer.0.next().await.unwrap().unwrap();
            match ping {
                Message::Ping(data) => peer.0.send(Message::Pong(data)).await.unwrap(),
                other => panic!("expected ping, got {other:?}"),
            }
        });
        assert!(result.is_ok());
    })
    .await
    .unwrap();
    let events: Vec<Value> = fs::read_to_string(log.path())
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once("socket_handoff "))
        .map(|(_, record)| serde_json::from_str(record).unwrap())
        .collect();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["conversation"], json!(conversation));
    assert_eq!(events[0]["outcome"], "ok");
    assert_eq!(events[0]["phase"], "completed");
    assert!(events[0]["pong_received_ms"].is_number());
}

#[tokio::test]
async fn idle_probe_accepts_unsolicited_pong_backlog() {
    use tokio::io::AsyncWriteExt;

    timeout(Duration::from_secs(5), async {
        let (server, provider) = setup();
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let (thread, mut peer) = tokio::join!(
            Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone),
            server.thread("a")
        );
        // Only the probe should consume these frames, not a parked reader.
        peer.0
            .get_mut()
            .write_all(&[0x8a, 0].repeat(1024))
            .await
            .unwrap();
        let mut thread = thread.unwrap();
        let (result, ()) = tokio::join!(
            thread.check_idle(protocol::IdleCheck::Parked(None)),
            async {
                let ping = peer.0.next().await.unwrap().unwrap();
                let Message::Ping(data) = ping else {
                    panic!("expected ping");
                };
                peer.0.send(Message::Pong(data)).await.unwrap();
            }
        );
        result.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn broadcasts_while_parked_do_not_discard_a_healthy_thread() {
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(after_bad_json(&provider), async {
            let mut peer = server.thread("a").await;
            malformed_answer(&mut peer).await;
            peer.send(json!({"method":"account/rateLimits/updated","params":{}}))
                .await;
            peer.send(json!({"method":"thread/status/changed","params":{
                "threadId":"a","status":{"type":"idle"}
            }}))
            .await;
            peer
        });
        // Send after the first turn has parked. Other clients' activity
        // does not change our transcript, even if their threads close.
        peer.send(json!({"method":"thread/started","params":{"thread":{"id":"b"}}}))
            .await;
        peer.send(json!({"method":"thread/settings/updated","params":{"threadId":"b"}}))
            .await;
        for status in ["active", "idle", "notLoaded"] {
            peer.send(json!({"method":"thread/status/changed","params":{
                "threadId":"b","status":{"type":status}
            }}))
            .await;
        }
        // A long idle notification backlog and an oversized idle event
        // must not prevent a valid follow-up on the same thread.
        for _ in 0..512 {
            peer.send(json!({"method":"thread/closed","params":{"threadId":"b"}}))
                .await;
        }
        peer.send(json!({"method":"thread/status/changed","params":{
            "threadId":"b","status":{"type":"idle"},
            "ignored":" ".repeat(70 * 1024)
        }}))
        .await;
        let nonce = vec![4, 2];
        peer.0
            .send(Message::Ping(nonce.clone().into()))
            .await
            .unwrap();
        assert_eq!(
            peer.0.next().await.unwrap().unwrap(),
            Message::Pong(nonce.into())
        );
        let (answer, ()) = tokio::join!(provider.generate_content(req), async {
            let turn = peer.read("turn/start").await;
            assert_eq!(turn["params"]["threadId"], "a");
            let delta = turn["params"]["input"][0]["text"].as_str().unwrap();
            assert!(delta.contains("please repair"));
            assert!(!delta.contains("initial-question"));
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
async fn closed_thread_is_retired_before_follow_up() {
    let (server, provider) = setup();
    timeout(Duration::from_secs(5), async {
        let (req, mut peer) = tokio::join!(after_bad_json(&provider), async {
            let mut peer = server.thread("a").await;
            malformed_answer(&mut peer).await;
            peer
        });
        peer.send(json!({"method":"thread/closed","params":{"threadId":"a"}}))
            .await;
        assert!(matches!(
            peer.0.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
        let (answer, ()) = tokio::join!(provider.generate_content(req), replay(&server));
        assert_eq!(answer.unwrap().usage.unwrap().total_tokens, 74);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_a_delayed_ack_before_interrupting() {
    use super::super::protocol;
    let (log, _guard, _other) = capture_log_with("debug,sashiko::ai::codex_messages=trace");
    let (server, provider) = setup();
    let stop = tokio::sync::watch::Sender::new(false);
    let client = async {
        let daemon = provider.connector.resolve().await.unwrap();
        let route = provider.routes.lock().unwrap()[0].clone();
        let thread = Thread::start(&daemon.path, &route, &TEST_TOOLS, ThreadMode::Standalone)
            .await
            .unwrap();
        let mut trace = Attempt::new(&route, &request());
        trace.trace_messages = true;
        let result = thread
            .run_until("prompt".into(), trace, stop.subscribe())
            .await;
        assert!(
            result
                .unwrap()
                .1
                .err()
                .unwrap()
                .to_string()
                .contains("cancelled")
        );
    };
    let serve = async {
        let mut peer = server.thread("a").await;
        let req = peer.read("turn/start").await;
        tool_usage(&mut peer).await;
        peer.answer("a", "one", &"early".repeat(16000)).await;
        peer.0
            .send(Message::Ping(Default::default()))
            .await
            .unwrap();
        assert!(peer.0.next().await.unwrap().unwrap().is_pong());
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
    // Shutdown won the select before the accepted turn started waiting.
    assert!(waits(&log, "turn").is_empty());
    let text = fs::read_to_string(log.path()).unwrap();
    assert!(text.contains("codex_message "));
    assert!(!text.contains("earlyearly") && !text.contains("turn/ack"));
    let records = usage_records(&log);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["wait_id"], Value::Null);
    assert_eq!(records[0]["input"], 140);
}

#[tokio::test]
async fn oversized_prompt_injects_prefix_chunks_before_turn_start() {
    let (log, _guard, _other) = capture_log_with("debug,sashiko::ai::wait=debug");
    let (server, provider) = setup();
    let stage = Uuid::new_v4();
    let block = format!("{}\n", "x".repeat(4000));
    let mut req = request();
    req.conversation_id = Some(stage);
    req.tools = None;
    req.messages = vec![
        crate::ai::AiMessage {
            role: AiRole::User,
            content: Some(block.repeat(120)),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        },
        crate::ai::AiMessage {
            role: AiRole::Assistant,
            content: Some("checked first batch".into()),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        },
        crate::ai::AiMessage {
            role: AiRole::User,
            content: Some(format!("{}final-question", block.repeat(290))),
            thought: None,
            thought_signature: None,
            tool_calls: None,
            tool_call_id: None,
        },
    ];
    let (expected_turns, _) = build_thread_prompt(&req);
    assert!(
        expected_turns.chars().count() > 1_048_576,
        "test prompt must exceed Codex's turn/start character limit"
    );

    let serve = async {
        let mut peer = server.connect().await;
        peer.start("oversized", |_| {}).await;
        let mut seen = String::new();
        let mut injected = 0usize;
        let turn = loop {
            let msg = peer.read_any().await;
            match msg["method"].as_str() {
                Some("thread/inject_items") => {
                    injected += 1;
                    assert_eq!(msg["params"]["threadId"], "oversized");
                    let items = msg["params"]["items"].as_array().unwrap();
                    assert_eq!(items.len(), 1);
                    assert_eq!(items[0]["type"], "message");
                    assert_eq!(items[0]["role"], "user");
                    assert_eq!(items[0]["content"][0]["type"], "input_text");
                    let chunk = items[0]["content"][0]["text"].as_str().unwrap();
                    assert!(!chunk.is_empty() && chunk.len() <= 512 * 1024);
                    seen.push_str(chunk);
                    peer.reply(&msg, json!({})).await;
                }
                Some("turn/start") => break msg,
                other => panic!("unexpected method {other:?}"),
            }
        };
        assert!(injected >= 2);
        assert_eq!(turn["params"]["model"], "test");
        assert_eq!(turn["params"]["effort"], "medium");
        assert_eq!(turn["params"]["input"][0]["type"], "text");
        let tail = turn["params"]["input"][0]["text"].as_str().unwrap();
        assert!(!tail.is_empty() && tail.chars().count() <= 1_048_576);
        seen.push_str(tail);
        assert_eq!(seen, expected_turns);
        peer.ack(&turn, "t1").await;
        peer.answer("oversized", "t1", "completed-oversized").await;
        peer.event(
            "oversized",
            "t1",
            "thread/tokenUsage/updated",
            json!({"tokenUsage":{"total":{"inputTokens":200,"outputTokens":10}}}),
        )
        .await;
        peer.done("oversized", "t1").await;
    };

    let (result, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(provider.generate_content(req), serve)
    })
    .await
    .unwrap();
    assert_eq!(
        result.unwrap().content.as_deref(),
        Some("completed-oversized")
    );
    assert!(!waits(&log, "thread/inject_items").is_empty());
}

#[tokio::test]
async fn long_synthesis_accepts_only_its_interrupted_tools_during_injection() {
    for matching in [true, false] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        timeout(Duration::from_secs(10), async {
            let (mut req, (mut peer, rpc)) = tokio::join!(final_request(&provider), async {
                let mut peer = server.thread("a").await;
                let rpc = tool_call(&mut peer).await;
                (peer, rpc)
            });
            req.messages[2].content = Some("x".repeat(1_100_000));
            let serve = async {
                let cancel = peer.read("turn/interrupt").await;
                peer.reply(&cancel, json!({})).await;
                peer.event(
                    "a",
                    "one",
                    "turn/completed",
                    json!({"turn":{"id":"one","status":"interrupted"}}),
                )
                .await;
                let inject = peer.read("thread/inject_items").await;
                tool_usage(&mut peer).await;
                peer.event(
                    "a",
                    "one",
                    "serverRequest/resolved",
                    json!({"requestId":rpc}),
                )
                .await;
                peer.reply(&inject, json!({})).await;
                tool_usage(&mut peer).await;
                peer.event(
                    "a",
                    if matching { "one" } else { "other" },
                    "item/completed",
                    json!({"item":{"type":"dynamicToolCall"}}),
                )
                .await;
                if matching {
                    let turn = peer.read("turn/start").await;
                    peer.ack(&turn, "two").await;
                    peer.answer("a", "two", "ok").await;
                    peer.done("a", "two").await;
                } else {
                    assert!(peer.0.next().await.unwrap().unwrap().is_ping());
                    assert!(matches!(
                        peer.0.next().await,
                        None | Some(Err(_) | Ok(Message::Close(_)))
                    ));
                }
            };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let generate = crate::ai::FAILED_USAGE.scope(
                Arc::new(move |model, usage| tx.send((model, usage)).unwrap()),
                provider.generate_content(req),
            );
            let (result, ()) = tokio::join!(generate, serve);
            if matching {
                let answer = result.unwrap();
                assert_eq!(answer.content.as_deref(), Some("ok"));
                assert_eq!(answer.usage.unwrap().total_tokens, 45);
            } else {
                assert!(result.unwrap_err().to_string().contains("not idle"));
                let (model, usage) = rx.try_recv().unwrap();
                assert_eq!(model, "test");
                assert_eq!(usage.total_tokens, 45);
                let records = usage_records(&log);
                assert_eq!(records.len(), 3);
                assert_eq!(records[1]["input_kind"], "interrupt");
                assert_eq!(records[2]["outcome"], "setup_error");
            }
            assert!(rx.try_recv().is_err());
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn final_injection_probe_runs_on_the_sender_and_observes_cancellation() {
    for case in ["closed", "cancel", "shutdown"] {
        timeout(Duration::from_secs(5), async {
            let (thread, mut peer, attempt, _) = stream_thread().await;
            let stop = tokio::sync::watch::Sender::new(false);
            let mut caller =
                Box::pin(thread.run_until("x".repeat(1_100_000), attempt, stop.subscribe()));
            tokio::select! {
                _ = &mut caller => panic!("request finished before final probe"),
                _ = async {
                    let chunk = peer.read("thread/inject_items").await;
                    peer.reply(&chunk, json!({})).await;
                    assert!(peer.0.next().await.unwrap().unwrap().is_ping());
                } => {}
            }
            // Stop polling the caller. Only the sender can now see closure
            // or cancellation and discard the thread without sending input.
            if case == "cancel" {
                drop(caller);
                peer.expect_close_after_terminal().await;
            } else {
                let expected = if case == "shutdown" {
                    stop.send(true).unwrap();
                    "shutting down"
                } else {
                    peer.send(json!({"method":"thread/closed","params":{"threadId":"a"}}))
                        .await;
                    "not idle"
                };
                peer.expect_close_after_terminal().await;
                let err = caller.await.err().unwrap();
                assert!(err.to_string().contains(expected), "{err:#}");
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn prefix_injection_accepts_delayed_confirmation_of_selected_settings() {
    timeout(Duration::from_secs(5), async {
        let (mut thread, mut peer, _, mut route) = stream_thread().await;
        route.effort = Some("high".into());
        let select = thread.select_route(&route, None, true, protocol::shutdown_signal());
        let (selected, ()) = tokio::join!(select, async {
            let update = peer.read("thread/settings/update").await;
            peer.reply(&update, json!({})).await;
        });
        selected.unwrap();
        // The notification is independent of the settings RPC reply.
        let event = json!({"method":"thread/settings/updated","params":{
            "threadId":"a","threadSettings":{"model":"test","effort":"high"}
        }});
        peer.send(event.clone()).await;
        let attempt = Attempt::new(&route, &request());
        let (reply, ()) = tokio::join!(thread.run("x".repeat(1_100_000), attempt), async {
            let chunk = peer.read("thread/inject_items").await;
            peer.send(event.clone()).await;
            peer.reply(&chunk, json!({})).await;
            peer.send(event).await;
            let start = peer.read("turn/start").await;
            assert_eq!(start["params"]["effort"], "high");
            peer.ack(&start, "next").await;
            peer.answer("a", "next", "ok").await;
            peer.done("a", "next").await;
        });
        reply.unwrap().1.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn silent_prefix_injection_discards_the_partial_thread() {
    use crate::ai::concurrency_limited_provider::ConcurrencyLimitedProvider;

    for (after_append, expected) in [
        (false, "thread/inject_items timed out"),
        (true, "prompt injection validation timed out"),
    ] {
        let (server, provider) = setup();
        let provider = Arc::new(provider);
        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let limited = ConcurrencyLimitedProvider::new(provider.clone(), permits.clone());
        let mut req = request();
        let stage = req.conversation_id.unwrap();
        req.messages[0].content = Some("x".repeat(1_100_000));
        let serve = async {
            let mut peer = server.thread("partial").await;
            let append = peer.read("thread/inject_items").await;
            if after_append {
                peer.reply(&append, json!({})).await;
                assert!(peer.0.next().await.unwrap().unwrap().is_ping());
            }
            // Keep the socket open without flushing an automatic pong.
            assert_eq!(permits.available_permits(), 0);
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            peer
        };
        let (result, mut peer) = timeout(Duration::from_secs(40), async {
            tokio::join!(limited.generate_content(req), serve)
        })
        .await
        .unwrap();
        tokio::time::resume();
        let err = result.unwrap_err();
        assert!(matches!(
            classify_ai_error(&err),
            AiErrorClass::Transient { .. }
        ));
        assert!(format!("{err:#}").contains(expected), "{err:#}");
        assert_eq!(permits.available_permits(), 1);
        assert!(
            provider
                .connector
                .resolve()
                .await
                .unwrap()
                .take(stage)
                .is_none()
        );
        let next = timeout(Duration::from_secs(2), peer.0.next())
            .await
            .unwrap();
        assert!(matches!(next, None | Some(Err(_) | Ok(Message::Close(_)))));
    }
}

#[tokio::test]
async fn failed_prefix_injection_drops_thread_without_starting_turn() {
    for failure in [
        "unsupported",
        "partial",
        "stale",
        "effort",
        "after-first",
        "after-last",
        "after-effort",
        "after-missing-effort",
        "after-pong",
        "closed",
        "active",
        "disconnect",
    ] {
        let (log, _guard, _other) = capture_log();
        let (server, provider) = setup();
        let mut req = request();
        let stage = req.conversation_id.unwrap();
        req.tools = None;
        req.messages[0].content = Some("y".repeat(1_700_000));

        let serve = async {
            let mut peer = server.connect().await;
            peer.start("broken-inject", |_| {}).await;
            if !matches!(failure, "unsupported" | "after-first") {
                let first = peer.read("thread/inject_items").await;
                peer.reply(&first, json!({})).await;
            }
            let inject = peer.read("thread/inject_items").await;
            match failure {
                "disconnect" => {
                    peer.reply(&inject, json!({})).await;
                    assert!(peer.0.next().await.unwrap().unwrap().is_ping());
                    return;
                }
                "closed" | "active" => {
                    let method = if failure == "closed" {
                        "thread/closed"
                    } else {
                        "thread/status/changed"
                    };
                    peer.send(json!({"method":method,"params":{
                        "threadId":"broken-inject","status":{"type":"active"}
                    }}))
                    .await;
                }
                "after-pong" => {
                    peer.reply(&inject, json!({})).await;
                    assert!(peer.0.next().await.unwrap().unwrap().is_ping());
                    peer.0.flush().await.unwrap(); // Send the automatic pong first.
                    peer.send(json!({"method":"thread/settings/updated","params":{
                        "threadId":"broken-inject","threadSettings":{"model":"other"}
                    }}))
                    .await;
                }
                "after-first" | "after-last" | "after-effort" | "after-missing-effort" => {
                    peer.reply(&inject, json!({})).await;
                    let settings = match failure {
                        "after-effort" => json!({"model":"test","effort":"low"}),
                        "after-missing-effort" => json!({"model":"test"}),
                        _ => json!({"model":"other","effort":"medium"}),
                    };
                    peer.send(json!({"method":"thread/settings/updated","params":{
                        "threadId":"broken-inject","threadSettings":settings
                    }}))
                    .await;
                    // No subsequent chunk or turn/start may pass the probe.
                    assert!(peer.0.next().await.unwrap().unwrap().is_ping());
                }
                "stale" => {
                    // Seeing the expected effort later cannot disambiguate
                    // an earlier update that omitted it.
                    for settings in [json!({"model":"test"}), json!({"effort":"medium"})] {
                        peer.send(json!({"method":"thread/settings/updated","params":{
                            "threadId":"broken-inject","threadSettings":settings
                        }}))
                        .await;
                    }
                    peer.reply(&inject, json!({})).await;
                }
                "effort" => {
                    peer.send(json!({"method":"thread/settings/updated","params":{
                        "threadId":"broken-inject","threadSettings":{"effort":"low"}
                    }}))
                    .await
                }
                _ => {
                    peer.send(json!({
                        "id": inject["id"],
                        "error": {"code": -32601, "message": "Method not found"}
                    }))
                    .await
                }
            }
            assert!(matches!(
                peer.0.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
        };

        let (result, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(provider.generate_content(req), serve)
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        if failure == "disconnect" {
            assert!(
                matches!(classify_ai_error(&error), AiErrorClass::Transient { .. }),
                "{error:#}"
            );
        } else if matches!(failure, "closed" | "active") {
            assert!(matches!(classify_ai_error(&error), AiErrorClass::Fatal));
            assert!(
                error
                    .to_string()
                    .contains("not idle during prompt injection"),
                "{error:#}"
            );
        } else if failure == "stale" {
            assert!(
                error
                    .to_string()
                    .contains("settings changed during prompt injection"),
                "{error:#}"
            );
        } else if failure == "effort" {
            assert!(format!("{error:#}").contains("reasoning effort"));
        } else if failure.starts_with("after-") {
            assert!(
                error
                    .to_string()
                    .contains("not idle after prompt injection"),
                "{error:#}"
            );
        }
        assert!(
            provider
                .connector
                .resolve()
                .await
                .unwrap()
                .take(stage)
                .is_none()
        );
        let records = usage_records(&log);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["outcome"], "setup_error");
        assert_eq!(records[0]["thread"], "broken-inject");
    }
}
