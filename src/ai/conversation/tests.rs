use super::*;
use crate::ai::{AiResponse, ProviderCapabilities};
use async_trait::async_trait;
use serde_json::json;

fn message(role: &str, text: &str) -> AiMessage {
    serde_json::from_value(json!({"role":role,"content":text})).unwrap()
}

#[test]
fn checkpoint_checks_the_entire_recorded_prefix() -> Result<()> {
    let id = Uuid::new_v4();
    let request = AiRequest {
        messages: vec![message("user", "original")],
        conversation_id: Some(id),
        ..Default::default()
    };
    let mut history = request.messages.clone();
    history.extend([message("tool", "evidence"), message("assistant", "invalid")]);
    let checkpoint = Checkpoint::new(&request, &history)?;
    let mut next = request.clone();
    next.messages = history;
    assert!(checkpoint.suffix(&next).is_err());
    next.messages.push(message("user", "correct the JSON"));
    assert_eq!(checkpoint.suffix(&next)?.len(), 1);
    for index in 0..3 {
        let mut changed = next.clone();
        changed.messages[index].content = Some("changed".into());
        assert!(checkpoint.suffix(&changed).is_err());
    }
    next.messages.truncate(1);
    assert!(checkpoint.suffix(&next).is_err());
    next.conversation_id = Some(Uuid::new_v4());
    assert!(checkpoint.suffix(&next).is_err());
    let wire = serde_json::to_value(Event::Checkpoint(checkpoint))?;
    assert_eq!(wire["action"], "checkpoint");
    assert!(serde_json::from_value::<Event>(wire).is_ok());
    Ok(())
}

#[derive(Default)]
struct Observer {
    checkpoints: Mutex<Vec<Uuid>>,
    closed: Mutex<Vec<Uuid>>,
}

#[async_trait]
impl AiProvider for Observer {
    async fn generate_content(&self, _: AiRequest) -> Result<AiResponse> {
        anyhow::bail!("not a model fixture")
    }
    fn get_capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            model_name: "fixture".into(),
            context_window_size: 1000,
        }
    }
    async fn checkpoint_conversation(&self, checkpoint: Checkpoint) -> Result<()> {
        self.checkpoints.lock().unwrap().push(checkpoint.id);
        Ok(())
    }
    fn close_conversation(&self, id: Uuid) {
        self.closed.lock().unwrap().push(id);
    }
}

#[tokio::test]
async fn decorators_forward_lifecycle_without_taking_generation_permits() -> Result<()> {
    use crate::ai::{
        backoff_provider::BackoffProvider,
        concurrency_limited_provider::ConcurrencyLimitedProvider,
        logging_provider::LoggingProvider, quota::QuotaManager,
    };
    let observer = Arc::new(Observer::default());
    let inner = Arc::new(LoggingProvider::new(observer.clone()));
    let inner = Arc::new(BackoffProvider::new(
        inner,
        Arc::new(QuotaManager::new()),
        None,
    ));
    let inner = Arc::new(ConcurrencyLimitedProvider::new(
        inner,
        Arc::new(tokio::sync::Semaphore::new(0)),
    ));
    let inner = Arc::new(crate::workflow::warm_gate::WarmTurnGateProvider::new(inner));
    #[cfg(feature = "cache")]
    let inner = Arc::new(crate::ai::cache::CachingAiProvider::new(inner, ":memory:", 1).await?);
    #[cfg(feature = "server")]
    let inner = Arc::new(crate::scan::TokenAccountingProvider::new(inner));
    let id = Uuid::new_v4();
    let request = AiRequest {
        conversation_id: Some(id),
        ..Default::default()
    };
    let checkpoint = Checkpoint::new(&request, &[])?;
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        inner.checkpoint_conversation(checkpoint),
    )
    .await??;
    {
        let _guard = Guard::new(inner.as_ref(), id);
    }
    assert_eq!(*observer.checkpoints.lock().unwrap(), vec![id]);
    assert_eq!(*observer.closed.lock().unwrap(), vec![id]);
    Ok(())
}

#[tokio::test]
async fn stateless_sessions_do_not_close_conversations() {
    struct Stage;
    #[async_trait]
    impl crate::ai::LlmSession for Stage {
        type Output = ();
        fn system_prompt(&self) -> String {
            String::new()
        }
        fn initial_user_prompt(&self) -> String {
            "fixture".into()
        }
        fn validate(&mut self, _: &AiResponse) -> Result<(), crate::ai::ValidationError> {
            Ok(())
        }
    }
    let observer = Observer::default();
    assert!(
        crate::ai::SessionRunner::new(&observer)
            .run(&mut Stage)
            .await
            .is_err()
    );
    assert!(observer.closed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn explicit_error_feedback_retires_the_previous_conversation_id() -> Result<()> {
    use crate::ai::{
        AiErrorClass, AiRequest, ErrorAction, LlmSession, RemoteAiError, SessionRunner,
        ValidationError,
    };
    #[derive(Default)]
    struct Provider {
        requests: Mutex<Vec<Uuid>>,
        closed: Mutex<Vec<Uuid>>,
    }
    #[async_trait]
    impl AiProvider for Provider {
        async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
            let id = request.conversation_id.unwrap();
            let mut requests = self.requests.lock().unwrap();
            if requests.is_empty() {
                requests.push(id);
                return Err(RemoteAiError {
                    message: "needs correction".into(),
                    class: AiErrorClass::Fatal,
                    terminal_non_completion: false,
                }
                .into());
            }
            assert_ne!(requests[0], id);
            assert!(self.closed.lock().unwrap().contains(&requests[0]));
            assert!(
                request
                    .messages
                    .iter()
                    .any(|m| m.content.as_deref() == Some("corrected input"))
            );
            requests.push(id);
            Ok(serde_json::from_value(json!({"content":"done"}))?)
        }
        fn uses_agent_tools(&self) -> bool {
            true
        }
        fn get_capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                model_name: "fixture".into(),
                context_window_size: 1000,
            }
        }
        fn close_conversation(&self, id: Uuid) {
            self.closed.lock().unwrap().push(id);
        }
    }
    struct Stage;
    #[async_trait]
    impl LlmSession for Stage {
        type Output = ();
        fn system_prompt(&self) -> String {
            String::new()
        }
        fn initial_user_prompt(&self) -> String {
            "initial".into()
        }
        fn validate(&mut self, _: &AiResponse) -> Result<(), ValidationError> {
            Ok(())
        }
        fn handle_provider_error(&mut self, _: &anyhow::Error, _: usize, _: bool) -> ErrorAction {
            ErrorAction::RetryWithFeedback("corrected input".into())
        }
    }
    let provider = Provider::default();
    SessionRunner::new(&provider).run(&mut Stage).await?;
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    assert_eq!(provider.closed.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn worker_owns_checkpoints_and_cancels_queued_requests_on_close_or_eof() -> Result<()> {
    let observer = Arc::new(Observer::default());
    let owner = Owned::new(observer.clone());
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let first_stop = owner.track(first);
    let second_stop = owner.track(second);
    let checkpoint = |id| {
        Checkpoint::new(
            &AiRequest {
                conversation_id: Some(id),
                ..Default::default()
            },
            &[],
        )
        .unwrap()
    };
    assert!(
        owner
            .apply(Event::Checkpoint(checkpoint(Uuid::new_v4())))
            .await
            .is_err()
    );
    owner.apply(Event::Checkpoint(checkpoint(first))).await?;
    owner.apply(Event::Close { id: first }).await?;
    assert!(first_stop.is_cancelled() && !second_stop.is_cancelled());
    assert!(
        owner.track(first).is_cancelled(),
        "a late request cannot reopen a closed stage"
    );
    assert!(
        owner
            .apply(Event::Checkpoint(checkpoint(first)))
            .await
            .is_err()
    );
    drop(owner);
    assert!(second_stop.is_cancelled());
    assert_eq!(*observer.checkpoints.lock().unwrap(), vec![first]);
    let closed = observer.closed.lock().unwrap();
    assert!(closed.contains(&first) && closed.contains(&second));
    Ok(())
}
