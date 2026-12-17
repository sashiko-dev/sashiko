use super::*;
use crate::ai::{AiMessage, AiUsage, ReasoningEffort};
use serde_json::json;
use std::time::Duration;

fn message(role: &str, text: &str) -> AiMessage {
    serde_json::from_value(json!({"role":role,"content":text})).unwrap()
}

fn fixture() -> (
    Sessions,
    Config,
    AiRequest,
    mpsc::Receiver<acp::Followup>,
    Arc<Slot>,
) {
    let initial = AiRequest {
        conversation_id: Some(Uuid::new_v4()),
        system: Some("stage instructions".into()),
        messages: vec![message("user", "large original context")],
        ..Default::default()
    };
    let mut history = initial.messages.clone();
    history.push(message("assistant", "first invalid answer"));
    let checkpoint = Checkpoint::new(&initial, &history).unwrap();
    let (channel, rx) = mpsc::channel(1);
    let slot = Arc::new(Slot {
        stop: CancellationToken::new(),
        state: tokio::sync::Mutex::new(State::Ready {
            native: Native {
                key: Key::new(&initial).unwrap(),
                channel,
                task: tokio::spawn(async {}),
            },
            checkpoint,
        }),
    });
    let sessions = Sessions::default();
    sessions
        .0
        .lock()
        .unwrap()
        .insert(initial.conversation_id.unwrap(), slot.clone());
    let mut next = initial;
    next.messages = history;
    next.messages.push(message("user", "correct the JSON"));
    let config = Config {
        model: "fixture".into(),
        binary: "not-used".into(),
        effort: None,
        context_window_size: 1000,
        timeout: Duration::from_secs(5),
    };
    (sessions, config, next, rx, slot)
}

fn reply(text: &str, reported: bool) -> acp::AcpPrompt {
    acp::AcpPrompt {
        text: text.into(),
        usage: AiUsage {
            prompt_tokens: 10,
            completion_tokens: 1,
            total_tokens: 11,
            reasoning_tokens: reported.then_some(1),
            cached_tokens: Some(5),
        },
        truncated: false,
        reported_usage: reported,
    }
}

#[tokio::test]
async fn temporary_errors_keep_their_class_and_release_the_failed_slot_after_cleanup() -> Result<()>
{
    use crate::ai::{RemoteAiError, classify_ai_error};
    for class in [
        AiErrorClass::Transient {
            retry_after: Duration::ZERO,
        },
        AiErrorClass::RateLimit {
            retry_after: Duration::ZERO,
        },
        AiErrorClass::RetrySession,
    ] {
        let (sessions, mut config, request, mut rx, slot) = fixture();
        let missing = tempfile::tempdir()?;
        config.binary = missing
            .path()
            .join("no-agent")
            .to_string_lossy()
            .into_owned();
        let (stop_cleanup, cleanup) = oneshot::channel();
        if let State::Ready { native, .. } = &mut *slot.state.lock().await {
            native.task = tokio::spawn(async move {
                let _ = cleanup.await;
            });
        }
        let mut generation = Box::pin(sessions.generate(&config, request.clone()));
        let turn = tokio::select! {
            turn = rx.recv() => turn.unwrap(),
            result = &mut generation => panic!("unexpected result: {result:?}"),
        };
        turn.reply
            .send(Err(RemoteAiError {
                message: "temporary fixture failure".into(),
                class,
                terminal_non_completion: false,
            }
            .into()))
            .map_err(|_| anyhow::anyhow!("caller left"))?;
        tokio::select! {
            _ = tokio::task::yield_now() => {},
            result = &mut generation => panic!("cleanup was not awaited: {result:?}"),
        }
        assert!(
            sessions
                .0
                .lock()
                .unwrap()
                .contains_key(&request.conversation_id.unwrap())
        );
        stop_cleanup.send(()).unwrap();
        let error = generation.await.unwrap_err();
        assert_eq!(classify_ai_error(&error), class);
        assert!(error.to_string().contains("temporary fixture failure"));
        assert!(slot.stop.is_cancelled());
        assert!(
            !sessions
                .0
                .lock()
                .unwrap()
                .contains_key(&request.conversation_id.unwrap())
        );
        let next = sessions
            .generate(&config, request.clone())
            .await
            .unwrap_err();
        assert!(next.to_string().contains("Failed to spawn"), "{next:#}");
        sessions.close(request.conversation_id.unwrap());
    }
    Ok(())
}

#[tokio::test]
async fn cached_initial_answers_do_not_require_a_native_actor() -> Result<()> {
    let sessions = Sessions::default();
    let request = AiRequest {
        conversation_id: Some(Uuid::new_v4()),
        ..Default::default()
    };
    sessions
        .checkpoint(Checkpoint::new(
            &request,
            &[message("assistant", "cached")],
        )?)
        .await?;
    assert!(sessions.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn idle_disconnects_are_transient_and_release_the_failed_slot() -> Result<()> {
    for after_send in [false, true] {
        let (sessions, config, request, mut rx, _) = fixture();
        let id = request.conversation_id.unwrap();
        let result = if after_send {
            let generate = sessions.generate(&config, request);
            let disconnected = async move {
                drop(rx.recv().await.context("missing continuation")?);
                drop(rx);
                Ok::<_, anyhow::Error>(())
            };
            let (result, disconnected) = tokio::join!(generate, disconnected);
            disconnected?;
            result
        } else {
            drop(rx);
            sessions.generate(&config, request).await
        };
        let error = result.unwrap_err();
        assert!(
            matches!(classify_ai_error(&error), AiErrorClass::Transient { .. }),
            "{error:#}"
        );
        assert!(!sessions.0.lock().unwrap().contains_key(&id));
    }
    Ok(())
}

#[tokio::test]
async fn only_new_feedback_is_sent_and_usage_is_not_fabricated() -> Result<()> {
    let (sessions, config, mut request, mut rx, slot) = fixture();
    for reported in [true, false] {
        let generate = sessions.generate(&config, request.clone());
        let native = async {
            let turn = rx.recv().await.unwrap();
            assert!(turn.prompt.contains("correct the JSON"));
            assert!(!turn.prompt.contains("large original context"));
            assert!(!turn.prompt.contains("stage instructions"));
            assert!(!turn.prompt.contains("first invalid answer"));
            turn.reply
                .send(Ok(reply("another answer", reported)))
                .map_err(|_| anyhow::anyhow!("caller left"))
        };
        let (response, native) = tokio::join!(generate, native);
        native?;
        let response = response?;
        assert_eq!(response.usage.is_some(), reported);
        if let Some(usage) = &response.usage {
            assert_eq!(usage.cached_tokens, Some(5));
            assert_eq!(usage.reasoning_tokens, Some(1));
        }
        let mut history = request.messages.clone();
        history.push(response.to_assistant_message());
        sessions
            .checkpoint(Checkpoint::new(&request, &history)?)
            .await?;
        request.messages = history;
        request.messages.push(message("user", "correct the JSON"));
        assert!(!slot.stop.is_cancelled());
    }
    sessions.close(request.conversation_id.unwrap());
    assert!(slot.stop.is_cancelled());
    assert!(sessions.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn changed_history_configuration_and_empty_deltas_do_not_restart() {
    for kind in 0..6 {
        let (sessions, config, mut request, mut rx, slot) = fixture();
        match kind {
            0 => request.messages[0].content = Some("changed evidence".into()),
            1 => request.messages[1].content = Some("changed answer".into()),
            2 => {
                request.messages.pop();
            }
            3 => request.system = Some("changed instructions".into()),
            4 => {
                request.tools = Some(vec![
                    serde_json::from_value(json!({
                "name":"extra","description":"extra","parameters":{"type":"object"}}))
                    .unwrap(),
                ])
            }
            5 => request.reasoning_effort = Some(ReasoningEffort::High),
            _ => unreachable!(),
        }
        assert!(sessions.generate(&config, request.clone()).await.is_err());
        assert!(slot.stop.is_cancelled());
        assert!(
            rx.try_recv().is_err(),
            "bad continuation sent a native prompt"
        );
        assert!(sessions.generate(&config, request.clone()).await.is_err());
        sessions.close(request.conversation_id.unwrap());
    }
}

#[tokio::test]
async fn checkpoint_must_match_the_request_that_completed() -> Result<()> {
    let (sessions, config, request, mut rx, slot) = fixture();
    let native = async {
        rx.recv()
            .await
            .unwrap()
            .reply
            .send(Ok(reply("invalid", true)))
            .map_err(|_| anyhow::anyhow!("caller left"))
    };
    let (response, native) = tokio::join!(sessions.generate(&config, request.clone()), native);
    native?;
    let mut history = request.messages.clone();
    history.push(response?.to_assistant_message());
    let mut checkpoint = Checkpoint::new(&request, &history)?;
    checkpoint.request[0] ^= 1;
    assert!(sessions.checkpoint(checkpoint).await.is_err());
    assert!(slot.stop.is_cancelled());
    assert!(sessions.generate(&config, request.clone()).await.is_err());
    assert!(rx.try_recv().is_err());
    sessions.close(request.conversation_id.unwrap());
    Ok(())
}

#[tokio::test]
async fn dropping_a_turn_cancels_the_native_actor_and_cannot_replay() -> Result<()> {
    let (sessions, config, request, mut rx, slot) = fixture();
    let mut generate = Box::pin(sessions.generate(&config, request.clone()));
    let pending = tokio::select! {
        pending = rx.recv() => pending.unwrap(),
        result = &mut generate => panic!("unexpected response: {result:?}"),
    };
    drop(generate);
    assert!(slot.stop.is_cancelled() && pending.reply.is_closed());
    assert!(sessions.generate(&config, request.clone()).await.is_err());
    sessions.close(request.conversation_id.unwrap());
    Ok(())
}

#[tokio::test]
async fn closing_a_queued_turn_prevents_it_starting() -> Result<()> {
    let (sessions, config, request, mut rx, slot) = fixture();
    let hold = slot.state.lock().await;
    let mut generate = Box::pin(sessions.generate(&config, request.clone()));
    tokio::select! {
        result = &mut generate => panic!("unexpected response: {result:?}"),
        _ = tokio::task::yield_now() => {},
    }
    sessions.close(request.conversation_id.unwrap());
    drop(hold);
    assert!(generate.await.is_err());
    assert!(slot.stop.is_cancelled() && rx.try_recv().is_err());
    Ok(())
}
