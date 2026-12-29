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

async fn share(provider: CodexCliProvider) -> Result<AiResponse> {
    let mut req = request();
    req.system = Some("original-system".repeat(1024));
    provider
        .warm_gate
        .prime(&provider.routes.lock().unwrap()[0], &req);
    let provider = Arc::new(provider);
    provider
        .wrap_before_dispatch(provider.clone(), None)
        .generate_content(req)
        .await
}

impl Server {
    async fn connect_with_home(&self) -> Peer {
        let mut peer = self.accept().await;
        let init = peer.read("initialize").await;
        peer.reply(&init, json!({"codexHome": self._dir.path()}))
            .await;
        peer.read("initialized").await;
        peer
    }

    pub(super) async fn fork_client(&self) -> Peer {
        let mut peer = self.connect_with_home().await;
        let read = peer.read("config/read").await;
        peer.reply(&read, json!({"config":{"mcp_servers":{"test_mcp":{}}}}))
            .await;
        peer
    }

    fn provider(&self) -> CodexCliProvider {
        let provider = configured(json!({"effort":"medium","auto_start":false}));
        let daemon = Daemon::new(self._dir.path().join("codex.sock"));
        *provider.connector.state.try_lock().unwrap() = Discovery::Running(Arc::new(daemon));
        provider
    }
}

fn reply(req: &Value, id: &str) -> Value {
    let p = &req["params"];
    json!({
        "thread":{"id":id,"sessionId":id,"ephemeral":p["ephemeral"],"forkedFromId":p["threadId"],"turns":[]},
        "cwd":p["cwd"],"model":p["model"],"approvalPolicy":"never","reasoningEffort":p["config"]["model_reasoning_effort"],
        "sandbox":{"type":"readOnly","networkAccess":false}
    })
}

impl Peer {
    pub(super) async fn create_template(&mut self, dir: &Path) -> Value {
        let root = self.name_template(dir).await;
        self.inspect(&root).await;
        root
    }

    async fn name_template(&mut self, dir: &Path) -> Value {
        let start = self.read("thread/start").await;
        let p = &start["params"];
        assert_eq!(p["ephemeral"], false);
        assert_eq!(
            p["dynamicTools"],
            json!([{
                "name":"git_show", "type":"function", "description":"show",
                "outputSchema": null,
                "inputSchema":{"type":"object","properties":{"object":{"type":"string"}}}
            }])
        );
        assert_eq!(p["config"]["mcp_servers.test_mcp.enabled"], false);
        assert_no_review_input(&start);
        let id = Uuid::new_v4().to_string();
        self.reply(&start, reply(&start, &id)).await;
        let name = self.read("thread/name/set").await;
        assert_eq!(name["params"]["threadId"], id);
        let path = dir.join(format!("sessions/rollout-test-{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            json!({
                "type":"session_meta", "payload":{
                    "originator":"codex-tui","id":id,"session_id":id,
                    "base_instructions":{"text":p["baseInstructions"]},
                    "dynamic_tools":p["dynamicTools"]
                }
            })
            .to_string(),
        )
        .unwrap();
        self.reply(&name, json!({})).await;
        let stop = self.read("thread/unsubscribe").await;
        assert_eq!(stop["params"]["threadId"], id);
        self.reply(&stop, json!({"status":"unsubscribed"})).await;
        json!({
            "id":id, "sessionId":id, "ephemeral":false, "preview":"", "turns":[],
            "name":name["params"]["name"], "status":{"type":"notLoaded"},
            "originator":"codex-tui","path":path,
        })
    }

    pub(super) async fn inspect(&mut self, root: &Value) {
        let read = self.read("thread/read").await;
        assert_eq!(read["params"]["threadId"], root["id"]);
        self.reply(&read, json!({"thread":root})).await;
    }

    pub(super) async fn fork(&mut self, root: &Value, id: &str) {
        let fork = self.read("thread/fork").await;
        assert_no_review_input(&fork);
        let p = &fork["params"];
        assert_eq!(p["threadId"], root["id"]);
        assert_eq!(p["ephemeral"], true);
        assert_eq!(p["excludeTurns"], true);
        assert_eq!(p["sandbox"], "read-only");
        assert_eq!(p["config"]["agents.enabled"], false);
        assert_eq!(p["config"]["features.multi_agent_v2"], false);
        assert_eq!(p["config"]["mcp_servers.test_mcp.enabled"], false);
        assert!(p.get("serviceName").is_none());
        assert!(p.get("dynamicTools").is_none());
        self.reply(&fork, reply(&fork, id)).await;
        self.inspect(root).await;
    }

    async fn begin_child(&mut self, id: &str) {
        let turn = self.read("turn/start").await;
        assert_eq!(turn["params"]["threadId"], id);
        assert!(turn.to_string().contains("original-system"));
        assert!(turn.to_string().contains("initial-question"));
        self.ack(&turn, "one").await;
    }

    async fn finish_child(&mut self, id: &str) {
        self.begin_child(id).await;
        self.answer(id, "one", "final").await;
        self.done(id, "one").await;
    }
}

async fn check_prefix_promotion(auto_start: bool, repeats: usize) {
    let (server, provider) = setup_with(json!({"effort":"medium", "auto_start":auto_start}));
    let provider = Arc::new(provider);
    let gated = provider.wrap_before_dispatch(provider.clone(), None);
    let (log, _guard, _other) = capture_log();
    timeout(Duration::from_secs(5), async {
        let mut req = request();
        for id in ["first", "second", "different"] {
            req.system = Some(if id == "different" {
                "original-system-other".repeat(repeats)
            } else {
                "original-system".repeat(repeats)
            });
            let serve = async {
                if id == "second" {
                    let mut peer = server.fork_client().await;
                    let root = peer.create_template(server._dir.path()).await;
                    peer.fork(&root, id).await;
                    peer.finish_child(id).await;
                } else {
                    let mut peer = server.connect_with_home().await;
                    peer.start(id, |_| {}).await;
                    peer.finish_child(id).await;
                }
            };
            let (answer, ()) = tokio::join!(review_turn(gated.clone(), req.clone()), serve);
            answer.unwrap();
        }
    })
    .await
    .unwrap();
    let usage = usage_records(&log);
    assert_eq!(usage.len(), 3);
    assert_eq!(usage[0]["cache_parent"], "isolated");
    assert_eq!(usage[1]["cache_parent"], "created");
    assert_eq!(usage[2]["cache_parent"], "isolated");
}

#[tokio::test]
async fn only_an_observed_prefix_match_promotes_an_independent_stage() {
    // A checkout normally requires an already running daemon. That
    // changes discovery, not which requests can share a cache parent.
    for auto_start in [false, true] {
        for repeats in [1, 1024] {
            check_prefix_promotion(auto_start, repeats).await;
        }
    }
}

#[tokio::test]
async fn missing_isolation_support_uses_a_fresh_restricted_standalone_thread() {
    let (server, provider) = setup();
    let provider = Arc::new(provider);
    let gated = provider.wrap_before_dispatch(provider.clone(), None);
    let (log, _guard, _other) = capture_log();
    timeout(Duration::from_secs(5), async {
        for tools in [true, false] {
            let mut req = request();
            if tools {
                req.system = Some("original-system".repeat(1024));
                provider
                    .warm_gate
                    .prime(&provider.routes.lock().unwrap()[0], &req);
            } else {
                req.tools = None;
            }
            let serve = async {
                let mut probe = server.connect().await;
                probe
                    .start("probe", |reply| {
                        reply
                            .as_object_mut()
                            .unwrap()
                            .remove("isolatedDynamicTools");
                    })
                    .await;
                assert!(matches!(
                    probe.0.next().await,
                    None | Some(Err(_) | Ok(Message::Close(_)))
                ));
                let mut peer = server.fork_client().await;
                let start = peer.read("thread/start").await;
                assert_no_review_input(&start);
                let p = &start["params"];
                assert_eq!(p["ephemeral"], true);
                assert_eq!(p["sandbox"], "read-only");
                assert_eq!(p["config"]["mcp_servers.test_mcp.enabled"], false);
                assert_eq!(p["config"]["features.shell_tool"], false);
                assert!(p.get("isolatedDynamicTools").is_none());
                assert_eq!(p.get("dynamicTools").is_some(), tools);
                peer.reply(&start, reply(&start, "standalone")).await;
                peer.begin_child("standalone").await;
                if tools {
                    // The first call is still in flight, but cannot warm a
                    // shared prefix. A matching sibling must lead now.
                    let (answer, ()) =
                        tokio::join!(review_turn(gated.clone(), req.clone()), async {
                            let mut sibling = server.fork_client().await;
                            let root = sibling.create_template(server._dir.path()).await;
                            sibling.fork(&root, "sibling").await;
                            sibling.finish_child("sibling").await;
                        });
                    answer.unwrap();
                }
                peer.answer("standalone", "one", "final").await;
                peer.done("standalone", "one").await;
            };
            let (answer, ()) = tokio::join!(gated.generate_content(req.clone()), serve);
            answer.unwrap();
        }
    })
    .await
    .unwrap();
    let usage = usage_records(&log);
    assert_eq!(usage.len(), 3);
    assert_eq!(usage[0]["cache_parent"], "created");
    assert!(usage[0]["warm_group"].is_string());
    assert_eq!(
        fs::read_to_string(log.path())
            .unwrap()
            .matches("codex_warm_leader ")
            .count(),
        2
    );
    assert!(
        usage[1..]
            .iter()
            .all(|u| u["cache_parent"] == "standalone" && u["warm_group"].is_null())
    );
}

#[tokio::test]
async fn simultaneous_and_later_runs_share_only_an_empty_parent() {
    let (server, first) = setup();
    let other = server.provider();
    let (log, _guard, _other) = capture_log();
    timeout(Duration::from_secs(5), async {
        let serve = async {
            let mut a = server.fork_client().await;
            let mut b = server.fork_client().await;
            // The first creator holds the reservation through publication.
            let root = tokio::select! {
                root = a.create_template(server._dir.path()) => {
                    b.inspect(&root).await;
                    root
                },
                root = b.create_template(server._dir.path()) => {
                    a.inspect(&root).await;
                    root
                },
            };
            tokio::join!(a.fork(&root, "a"), b.fork(&root, "b"));
            tokio::join!(a.finish_child("a"), b.finish_child("b"));
            root
        };
        let (a, b, root) = tokio::join!(share(first), share(other), serve);
        a.unwrap();
        b.unwrap();
        reuse(&server, &root).await;
    })
    .await
    .unwrap();
    let log = fs::read_to_string(log.path()).unwrap();
    assert_eq!(log.matches(r#""cache_parent":"created""#).count(), 1);
    assert_eq!(log.matches(r#""cache_parent":"reused""#).count(), 2);
    assert!(!log.contains("initial-question"));
}

async fn first_run(server: &Server) -> Value {
    let provider = server.provider();
    let (answer, root) = tokio::join!(share(provider), async {
        let mut peer = server.fork_client().await;
        let root = peer.create_template(server._dir.path()).await;
        peer.fork(&root, "child").await;
        peer.finish_child("child").await;
        root
    });
    answer.unwrap();
    root
}

#[tokio::test]
async fn changed_effort_uses_its_own_parent_and_preserves_the_original() {
    let (server, _) = setup();
    timeout(Duration::from_secs(5), async {
        let original = first_run(&server).await;
        let provider = server.provider();
        provider.routes.lock().unwrap()[0].effort = Some("high".into());
        let (answer, ()) = tokio::join!(share(provider), async {
            let mut peer = server.fork_client().await;
            let high = peer.create_template(server._dir.path()).await;
            assert_ne!(original["name"], high["name"]);
            peer.fork(&high, "high").await;
            peer.finish_child("high").await;
        });
        answer.unwrap();
        reuse(&server, &original).await;
    })
    .await
    .unwrap();
}

async fn reuse(server: &Server, root: &Value) {
    let later = server.provider();
    let (answer, ()) = tokio::join!(share(later), async {
        let mut peer = server.fork_client().await;
        peer.inspect(root).await;
        peer.fork(root, "c").await;
        peer.finish_child("c").await;
    });
    answer.unwrap();
}

async fn pending_parent(server: &Server) -> (Value, fs::File) {
    let provider = server.provider();
    let (answer, root) = tokio::join!(share(provider), async {
        let mut peer = server.fork_client().await;
        let root = peer.name_template(server._dir.path()).await;
        let read = peer.read("thread/read").await;
        peer.send(json!({"id":read["id"],"error":{"code":-32603}}))
            .await;
        server
            .thread("standalone")
            .await
            .finish_child("standalone")
            .await;
        root
    });
    answer.unwrap();
    let mut entries = fs::read_dir(server._dir.path().join("cache/sashiko/codex")).unwrap();
    let path = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    let index = fs::File::options().write(true).open(path).unwrap();
    (root, index)
}

#[tokio::test]
async fn failed_publication_rechecks_the_named_parent_instead_of_creating_more() {
    let (server, _) = setup();
    timeout(Duration::from_secs(5), async {
        let (root, index) = pending_parent(&server).await;
        let now = std::time::SystemTime::now();
        for modified in [
            now + Duration::from_secs(60),
            now - Duration::from_secs(240),
        ] {
            index.set_modified(modified).unwrap();
            let later = server.provider();
            let (answer, ()) = tokio::join!(share(later), async {
                let mut peer = server.fork_client().await;
                let mut mismatch = root.clone();
                mismatch["originator"] = json!("other");
                peer.inspect(&mismatch).await;
                server
                    .thread("standalone")
                    .await
                    .finish_child("standalone")
                    .await;
            });
            answer.unwrap();
        }
        reuse(&server, &root).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn expired_pending_parent_is_replaced_only_if_still_invalid() {
    for valid in [true, false] {
        let (server, _) = setup();
        timeout(Duration::from_secs(5), async {
            let (root, index) = pending_parent(&server).await;
            index
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(360))
                .unwrap();
            if valid {
                reuse(&server, &root).await;
                return;
            }
            inject_history(&root);
            let provider = server.provider();
            let (answer, replacement) = tokio::join!(share(provider), async {
                let mut peer = server.fork_client().await;
                peer.inspect(&root).await;
                let replacement = peer.create_template(server._dir.path()).await;
                assert_ne!(root["id"], replacement["id"]);
                peer.fork(&replacement, "replacement").await;
                peer.finish_child("replacement").await;
                replacement
            });
            answer.unwrap();
            reuse(&server, &replacement).await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn replaces_a_missing_or_modified_parent_without_reusing_history() {
    let (server, _) = setup();
    timeout(Duration::from_secs(5), async {
        let mut root = first_run(&server).await;
        for missing in [true, false] {
            let provider = server.provider();
            let (answer, replacement) = tokio::join!(share(provider), async {
                let mut peer = server.fork_client().await;
                if missing {
                    let read = peer.read("thread/read").await;
                    assert_eq!(read["params"]["threadId"], root["id"]);
                    peer.send(json!({"id":read["id"],"error":{
                        "code":-32600, "message":format!("thread not loaded: {}",root["id"])
                    }}))
                    .await;
                } else {
                    inject_history(&root);
                    peer.inspect(&root).await;
                }
                let replacement = peer.create_template(server._dir.path()).await;
                assert_ne!(root["id"], replacement["id"]);
                peer.fork(&replacement, "replacement").await;
                peer.finish_child("replacement").await;
                replacement
            });
            answer.unwrap();
            root = replacement;
        }
    })
    .await
    .unwrap();
}

fn inject_history(root: &Value) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(root["path"].as_str().unwrap())
        .unwrap();
    writeln!(
        file,
        "\n{}",
        json!({"type":"response_item", "payload":"not a visible turn"})
    )
    .unwrap();
}

#[tokio::test]
async fn invalid_rollout_paths_and_oversized_metadata_force_replacement() {
    let (server, _) = setup();
    timeout(Duration::from_secs(5), async {
        let mut root = first_run(&server).await;
        for case in [
            "outside",
            "traversal",
            "wrong id",
            "wrong prefix",
            "wrong tools",
            "large",
        ] {
            let path = Path::new(root["path"].as_str().unwrap());
            let dir = path.parent().unwrap();
            let id = root["id"].as_str().unwrap();
            let name = path.file_name().unwrap();
            // Preserve otherwise valid metadata, including at the rejected path.
            let invalid = match case {
                "outside" => server._dir.path().join(name),
                "traversal" => dir.join("../sessions").join(name),
                "wrong id" => dir.join(format!("rollout-test-{}.jsonl", Uuid::new_v4())),
                "wrong prefix" => dir.join(format!("other-{id}.jsonl")),
                "wrong tools" => {
                    let mut meta: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                    meta["payload"]["dynamic_tools"][0]["name"] = json!("other");
                    fs::write(path, meta.to_string()).unwrap();
                    path.to_owned()
                }
                _ => {
                    let mut data = fs::read(path).unwrap();
                    data.resize(64 * 1024 + 1, b' ');
                    fs::write(path, data).unwrap();
                    path.to_owned()
                }
            };
            if !invalid.exists() {
                fs::copy(path, &invalid).unwrap();
            }
            root["path"] = json!(invalid);
            let provider = server.provider();
            let (result, new) = tokio::join!(share(provider), async {
                let mut peer = server.fork_client().await;
                peer.inspect(&root).await;
                let replacement = peer.create_template(server._dir.path()).await;
                assert_ne!(replacement["id"], root["id"], "{case}");
                peer.fork(&replacement, "fresh").await;
                peer.finish_child("fresh").await;
                replacement
            });
            result.unwrap();
            root = new;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejected_program_and_rate_limit_stop_parent_setup() {
    for method in ["thread/start", "thread/read", "thread/fork"] {
        for limited in [false, true] {
            let (server, provider) = setup_with(json!({
                "effort":"medium", "cyber_access_program":"standard"
            }));
            let serve = async {
                let mut peer = server.fork_client().await;
                match method {
                    "thread/read" => drop(peer.name_template(server._dir.path()).await),
                    "thread/fork" => drop(peer.create_template(server._dir.path()).await),
                    _ => (),
                }
                let req = peer.read(method).await;
                if limited {
                    peer.send(
                        json!({"id":req["id"],"error":{"code":429,"message":"rate limited"}}),
                    )
                    .await;
                } else {
                    peer.send(json!({"method":"configWarning","params":{
                        "threadId": (method == "thread/fork").then_some("child"),
                        "summary":"ignored `access_programs.cyber`"
                    }}))
                    .await;
                }
            };
            let (result, ()) = timeout(Duration::from_secs(5), async {
                tokio::join!(share(provider), serve)
            })
            .await
            .unwrap();
            let error = result.unwrap_err();
            if limited {
                assert!(
                    matches!(classify_ai_error(&error), AiErrorClass::RateLimit { .. }),
                    "{method}: {error:#}"
                );
            } else {
                assert!(
                    error
                        .to_string()
                        .contains("did not accept the configured cyber tier"),
                    "{method}: {error:#}"
                );
            }
        }
    }
}

#[tokio::test]
async fn missing_codex_home_explains_standalone_thread() {
    let (server, provider) = setup();
    let (log, _guard, _other) = capture_log();
    let (answer, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(share(provider), async {
            let mut peer = server.thread("standalone").await;
            peer.finish_child("standalone").await;
        })
    })
    .await
    .unwrap();
    answer.unwrap();
    let trace = fs::read_to_string(log.path()).unwrap();
    assert!(
        trace.contains("daemon did not provide an absolute codexHome"),
        "{trace}"
    );
}

#[tokio::test]
async fn malformed_fork_reply_logs_the_parse_error() {
    let (server, provider) = setup();
    let (log, _guard, _other) = capture_log();
    timeout(Duration::from_secs(5), async {
        let root = first_run(&server).await;
        let (answer, ()) = tokio::join!(share(provider), async {
            let mut peer = server.fork_client().await;
            peer.inspect(&root).await;
            peer.read("thread/fork").await;
            peer.0.send(Message::Text("{".into())).await.unwrap();
            server
                .thread("standalone")
                .await
                .finish_child("standalone")
                .await;
        });
        answer.unwrap();
    })
    .await
    .unwrap();
    let trace = fs::read_to_string(log.path()).unwrap();
    assert!(
        trace.contains("invalid JSON from Codex daemon: "),
        "{trace}"
    );
    assert!(trace.contains("line 1 column 1"), "{trace}");
}

#[tokio::test]
async fn child_settings_updates_during_parent_verification_discard_the_fork() {
    let (server, _) = setup();
    timeout(Duration::from_secs(5), async {
        let root = first_run(&server).await;
        let (answer, ()) = tokio::join!(share(server.provider()), async {
            let mut peer = server.fork_client().await;
            peer.inspect(&root).await;
            let fork = peer.read("thread/fork").await;
            peer.reply(&fork, reply(&fork, "child")).await;
            let read = peer.read("thread/read").await;
            assert_eq!(read["params"]["threadId"], root["id"]);
            // Even an update matching the requested effort invalidates the fork.
            peer.send(json!({"method":"thread/settings/updated","params":{
                "threadId":"child","threadSettings":{"effort":"medium"}
            }}))
            .await;
            assert!(matches!(
                peer.0.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
            let mut standalone = server.thread("standalone").await;
            standalone.finish_child("standalone").await;
        });
        answer.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_or_raced_forks_receive_no_review_input() {
    let (server, _) = setup();
    let (log, _guard, _other) = capture_log();
    timeout(Duration::from_secs(5), async {
        let root = first_run(&server).await;
        for changed in [false, true] {
            let provider = server.provider();
            let (answer, ()) = tokio::join!(share(provider), async {
                let mut peer = server.fork_client().await;
                peer.inspect(&root).await;
                let fork = peer.read("thread/fork").await;
                if changed {
                    inject_history(&root);
                    peer.reply(&fork, reply(&fork, "tainted")).await;
                    peer.inspect(&root).await;
                } else {
                    peer.send(json!({"id":fork["id"],"error":{
                        "code":-32601, "message":"fork unsupported: token=private-token",
                        "data":"private details"
                    }}))
                    .await;
                }
                let mut standalone = server.thread("standalone").await;
                standalone.finish_child("standalone").await;
            });
            answer.unwrap();
        }
    })
    .await
    .unwrap();
    let trace = fs::read_to_string(log.path()).unwrap();
    assert!(
        trace.contains("fork unsupported: token=[REDACTED]"),
        "{trace}"
    );
    assert!(
        trace.contains("Codex parent changed during fork"),
        "{trace}"
    );
    assert!(!trace.contains("private-token") && !trace.contains("private details"));
}
