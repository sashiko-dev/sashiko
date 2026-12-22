use super::*;
use serde_json::json;
use tokio::{
    io::{AsyncWriteExt, duplex},
    sync::oneshot,
};

#[tokio::test]
async fn sdk_retains_one_session_across_corrected_prompts() -> Result<()> {
    let (client, agent) = duplex(8192);
    let (read, write) = tokio::io::split(client);
    let streams = ByteStreams::new(write.compat_write(), read.compat());
    let (first, answer) = oneshot::channel();
    let (next, continuation) = Continuation::new(first);
    let driver = Client
        .v1()
        .connect_with(streams, async |cx: ConnectionTo<Agent>| {
            Ok(exchange(
                cx,
                "/tmp".into(),
                "full original context",
                Options {
                    continuation: Some(continuation),
                    server: Some(
                        McpServerHttp::new("fixture", "http://127.0.0.1:1234/mcp").headers(vec![
                            agent_client_protocol::v1::schema::HttpHeader::new(
                                "Authorization",
                                "Bearer fixture-secret",
                            ),
                        ]),
                    ),
                    ..Default::default()
                },
                &tracing::Dispatch::none(),
            )
            .await)
        });
    let peer = async {
        let (read, mut write) = tokio::io::split(agent);
        let mut requests = BufReader::new(read).lines();
        let mut next = async || {
            serde_json::from_str::<Value>(&requests.next_line().await.unwrap().unwrap()).unwrap()
        };
        let mut send = async |message: Value| {
            write
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap()
        };
        let init = next().await;
        assert_eq!(init["method"], "initialize");
        send(
            json!({"jsonrpc":"2.0","id":init["id"],"result":{"protocolVersion":1,
            "agentCapabilities":{"mcpCapabilities":{"http":true}}}}),
        )
        .await;
        let new = next().await;
        assert_eq!(new["method"], "session/new");
        send(json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"retained"}})).await;
        for (index, expected) in [
            "full original context",
            "correct JSON once",
            "correct JSON twice",
        ]
        .iter()
        .enumerate()
        {
            let prompt = next().await;
            assert_eq!(prompt["method"], "session/prompt");
            assert_eq!(prompt["params"]["sessionId"], "retained");
            assert_eq!(prompt["params"]["prompt"][0]["text"], *expected);
            send(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"retained",
                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":format!("reply{index} fixture-secret")}}}})).await;
            send(
                json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn",
                "usage":{"inputTokens":10,"outputTokens":1,"totalTokens":11,
                "thoughtTokens":index,"cachedReadTokens":5}}}),
            )
            .await;
        }
        write
    };
    let caller = async {
        let first = answer.await??;
        assert_eq!(first.text, "reply0 [REDACTED]");
        assert!(first.reported_usage);
        assert_eq!(first.usage.cached_tokens, Some(5));
        assert_eq!(first.usage.reasoning_tokens, Some(0));
        for (index, prompt) in ["correct JSON once", "correct JSON twice"]
            .iter()
            .enumerate()
        {
            let (reply, response) = oneshot::channel();
            next.send(Followup {
                prompt: (*prompt).into(),
                deadline: (
                    tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                    AcpError::fatal("fixture timeout"),
                ),
                reply,
            })
            .await?;
            let response = response.await??;
            assert_eq!(response.text, format!("reply{} [REDACTED]", index + 1));
            assert_eq!(response.usage.reasoning_tokens, Some(index + 1));
            assert_eq!(response.usage.total_tokens, 11);
        }
        drop(next);
        Ok::<_, anyhow::Error>(())
    };
    let (driver, _write, caller) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(driver, peer, caller)
    })
    .await?;
    driver??;
    caller?;
    Ok(())
}
