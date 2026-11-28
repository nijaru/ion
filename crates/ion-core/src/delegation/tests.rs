use super::*;
use crate::{Clock, MonotonicTime, clock::test_clock::FakeClock};
use std::time::Duration;
use tokio::sync::Notify;

#[test]
fn background_refusal_has_no_session_fault() {
    let error: Box<dyn std::error::Error + Send + Sync> =
        Box::new(BackgroundStartError::Refused("owner at capacity".into()));
    assert!(matches!(
        error.downcast_ref::<BackgroundStartError>(),
        Some(BackgroundStartError::Refused(reason)) if reason == "owner at capacity"
    ));
    assert!(error.source().is_none());
}

#[test]
fn background_infrastructure_preserves_the_typed_session_cause() {
    let error: Box<dyn std::error::Error + Send + Sync> = Box::new(
        BackgroundStartError::Infrastructure(crate::SessionError::InvalidHistory),
    );
    assert!(matches!(
        error.downcast_ref::<BackgroundStartError>(),
        Some(BackgroundStartError::Infrastructure(_))
    ));
    assert!(matches!(
        error
            .source()
            .and_then(|cause| cause.downcast_ref::<crate::SessionError>()),
        Some(crate::SessionError::InvalidHistory)
    ));
}

fn parent_invocation(root: &std::path::Path) -> (Arc<Session>, ModelRef, ion_ai::ToolCall) {
    let session = Arc::new(Session::create(root.join("parent.sqlite"), None).unwrap());
    let model = ModelRef {
        provider: "fixture".into(),
        model: "fixture".into(),
    };
    session
        .begin_turn("delegate".into(), model.clone())
        .unwrap();
    let call = ion_ai::ToolCall {
        id: "call".into(),
        name: "delegate".into(),
        arguments: serde_json::json!({"session": session.id(), "turn": 1, "assistant_entry": 2, "ordinal": 0}),
        raw_arguments: None,
    };
    session
        .record_assistant(
            1,
            Message {
                role: ion_ai::Role::Assistant,
                content: vec![ion_ai::Content::ToolCall(call.clone())],
                provider_replay: None,
            },
            ion_ai::Usage::unknown(),
            false,
        )
        .unwrap();
    (session, model, call)
}

#[tokio::test]
async fn delegation_requires_live_authority_and_a_valid_context() {
    let root = std::env::temp_dir().join(format!("ion-delegation-port-{}", uuid::Uuid::new_v4()));
    let (session, model, call) = parent_invocation(&root);
    let before = session.view().unwrap().entries;
    let task = |context| {
        DelegationTask::new(
            DelegationSpec {
                target: context,
                cwd: None,
                model: model.clone(),
                reasoning: Reasoning::ProviderDefault,
                execution_timeout_ms: None,
                authority: AuthorityScope::new("child/v1").unwrap(),
                input: Message::user_input("child".into(), []),
            },
            |_, _, _| panic!("cold child work ran without live dispatch authority"),
        )
        .unwrap()
    };
    let untracked = crate::ToolInvocation::untracked(&call, CancellationToken::new());
    assert!(
        untracked
            .delegate(task(DelegationTarget::Fresh {
                directory: root.join("children")
            }))
            .await
            .is_err()
    );
    let live = CancellationToken::new();
    let (invocation, gateway) = crate::ToolInvocation::admitted(
        &call,
        live.clone(),
        session.id(),
        1,
        session.tool_occurrence(1, "call").unwrap(),
        None,
        ion_ai::Reasoning::ProviderDefault,
    );
    let rejected = gateway
        .run(
            &crate::TokioClock::default(),
            &session,
            &live,
            invocation.delegate(task(DelegationTarget::Fork {
                directory: root.join("children"),
                point: crate::ForkPoint::AfterTurn(1),
            })),
        )
        .await
        .unwrap();
    assert!(
        rejected.is_err(),
        "an unsettled Turn is not a valid fork boundary"
    );
    assert!(
        !live.is_cancelled(),
        "invalid context choice is a refusal, not an infrastructure fault"
    );
    assert!(
        invocation
            .delegate(task(DelegationTarget::Fresh {
                directory: root.join("children")
            }))
            .await
            .is_err(),
        "a surviving historical invocation cannot revive its closed port"
    );
    let stop = CancellationToken::new();
    let (invocation, gateway) = crate::ToolInvocation::admitted(
        &call,
        stop.clone(),
        session.id(),
        1,
        session.tool_occurrence(1, "call").unwrap(),
        None,
        ion_ai::Reasoning::ProviderDefault,
    );
    stop.cancel();
    assert!(
        gateway
            .run(
                &crate::TokioClock::default(),
                &session,
                &stop,
                invocation.delegate(task(DelegationTarget::Fresh {
                    directory: root.join("children")
                }))
            )
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(session.view().unwrap().entries, before);
    assert!(!root.join("children").exists());
    drop(session);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn foreground_child_joins_before_the_deadline_or_transfers_at_expiry() {
    struct Destination {
        owner: uuid::Uuid,
        custody: oneshot::Sender<crate::Operation<DelegationReceipt, crate::SessionError>>,
    }

    impl BackgroundSlot for Destination {
        fn owner(&self) -> uuid::Uuid {
            self.owner
        }

        fn reserve(&mut self) -> Result<CancellationToken, String> {
            Ok(CancellationToken::new())
        }

        fn install<'a>(
            self: Box<Self>,
            job: &'a mut BackgroundJob,
        ) -> BoxFuture<'a, Result<DelegationReceipt, BackgroundStartError>> {
            Box::pin(async move {
                let (receipt, operation) = job.start(self.owner, || {}).await?;
                assert!(self.custody.send(operation).is_ok());
                Ok(receipt)
            })
        }
    }

    for expire in [false, true] {
        let root =
            std::env::temp_dir().join(format!("ion-delegation-clock-{}", uuid::Uuid::new_v4()));
        let (session, model, call) = parent_invocation(&root);
        let clock = FakeClock::default();
        let stop = CancellationToken::new();
        let (invocation, gateway) = crate::ToolInvocation::admitted(
            &call,
            stop.clone(),
            session.id(),
            1,
            session.tool_occurrence(1, "call").unwrap(),
            None,
            Reasoning::ProviderDefault,
        );
        let entered = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let (custody, mut transfer) = oneshot::channel();
        let budget = Duration::from_millis(50);
        let task = DelegationTask::new(
            DelegationSpec {
                target: DelegationTarget::Fresh {
                    directory: root.join("children"),
                },
                cwd: None,
                model,
                reasoning: Reasoning::ProviderDefault,
                execution_timeout_ms: None,
                authority: AuthorityScope::new("child/v1").unwrap(),
                input: Message::user_input("child".into(), []),
            },
            {
                let entered = entered.clone();
                let finish = finish.clone();
                move |_, _, _| {
                    Box::pin(async move {
                        entered.notify_one();
                        finish.notified().await;
                        DelegationCompletion {
                            result: Err(DelegationFailure::Execution(
                                "fixture declined child input".into(),
                            )),
                            execution_timed_out: false,
                            elapsed_ms: None,
                            partial_output: None,
                        }
                    })
                }
            },
        )
        .unwrap()
        .in_background_after(
            Destination {
                owner: uuid::Uuid::new_v4(),
                custody,
            },
            budget,
        );

        let drive = async {
            assert_eq!(
                clock.next_sleep().await,
                MonotonicTime::from_elapsed(budget)
            );
            entered.notified().await;
            clock.advance(budget - Duration::from_millis(1));
            assert!(matches!(
                transfer.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            if expire {
                clock.advance(Duration::from_millis(1));
                let operation = transfer.await.unwrap();
                let saved = session.view().unwrap().delegations();
                assert!(saved[0].transferred);
                assert!(saved[0].outcome.is_none());
                finish.notify_one();
                Some(operation.await.unwrap())
            } else {
                finish.notify_one();
                None
            }
        };
        let (receipt, background) = tokio::join!(
            gateway.run(&clock, &session, &stop, invocation.delegate(task)),
            drive,
        );
        let receipt = receipt.unwrap().unwrap();
        assert_eq!(receipt.transferred, expire);
        assert_eq!(receipt.outcome.is_some(), !expire);
        let joined = background.unwrap_or(receipt);
        assert!(matches!(
            joined.outcome,
            Some(DelegationOutcome::Joined {
                execution_timed_out: false,
                ..
            })
        ));
        assert_eq!(session.view().unwrap().delegations(), [joined]);
        assert_eq!(clock.pending_sleeps(), 0);
        assert_eq!(
            clock.now(),
            MonotonicTime::from_elapsed(if expire {
                budget
            } else {
                budget - Duration::from_millis(1)
            })
        );
        session.shutdown().await.unwrap();
        drop(session);
        std::fs::remove_dir_all(root).unwrap();
    }
}
