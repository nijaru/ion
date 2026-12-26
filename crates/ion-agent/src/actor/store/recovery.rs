use super::*;
use crate::{Admission, ReceiptStatus, Runtime, ScriptedProvider, Session};
use ion_ai::{
    ContentPart, Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason, Usage,
};
use ion_session::{RequestKey, TurnOutcome};

fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    }
}

fn answer(text: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(text.into())],
        stop: StopReason::EndTurn,
        usage: Some(Usage {
            input: 3,
            output: 1,
            ..Default::default()
        }),
        response_id: None,
    }
}

async fn submit(session: &Session) -> Admission {
    session
        .submit_keyed(
            RequestKey("once".into()),
            Message {
                role: Role::User,
                parts: vec![ContentPart::Text("finish".into())],
            },
        )
        .await
        .unwrap()
}

async fn lose_end_ack(rt: &Runtime, path: &std::path::Path) -> (Session, crate::Run) {
    let session = rt.open_new(path).await.unwrap();
    session
        .port
        .commit(|s| {
            s.lose_ack = Some("turn_ended");
            Ok(())
        })
        .await
        .unwrap();
    let mut observer = session.observe();
    let Admission::Started(run) = submit(&session).await else {
        panic!()
    };
    assert_eq!(run.turn(), TurnId(1));
    assert!(matches!(
        run.wait().await,
        Err(RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_)
        ))
    ));
    assert!(matches!(
        session.close().await,
        Err(RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_)
        ))
    ));
    while let Some(notice) = observer.recv().await {
        assert!(!matches!(
            notice,
            Notice::Lagged { .. }
                | Notice::TurnSettled { .. }
                | Notice::Committed(Record {
                    entry: Entry::TurnEnded { .. }
                        | Entry::TurnStarted {
                            turn: TurnId(2),
                            ..
                        }
                        | Entry::AssistantCommitted {
                            stop: StopReason::EndTurn,
                            ..
                        },
                    ..
                })
        ));
    }
    let session = rt.open_existing(path).await.unwrap();
    let rev = session.revision().await.unwrap();
    let saved = session
        .port
        .call(|s| Ok(s.journal().lookup_key(&RequestKey("once".into()))?.unwrap()))
        .await
        .unwrap();
    let Admission::Existing {
        receipt,
        status: ReceiptStatus::Settled(TurnOutcome::Completed),
    } = submit(&session).await
    else {
        panic!()
    };
    assert_eq!(receipt, saved);
    assert_eq!(receipt.turn, run.turn());
    assert_eq!(receipt.key, RequestKey("once".into()));
    assert_eq!(receipt.ended, Some(TurnOutcome::Completed));
    assert_eq!(session.revision().await.unwrap(), rev);
    (session, run)
}

#[tokio::test]
async fn lost_continuation_ack_keeps_the_original_wait_target() {
    let script = Arc::new(ScriptedProvider::new([
        Response {
            parts: vec![ContentPart::ToolCall {
                id: "c".into(),
                name: "compact".into(),
                args: serde_json::json!({"continue_after_compaction":true}),
                replay: None,
            }],
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        },
        answer("answer"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(crate::CompactTool)])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (session, old) = lose_end_ack(&rt, &dir.path().join("lost.db")).await;
    let target = session.recovery().await.unwrap().unwrap();
    assert_eq!(target.turn, TurnId(2));
    assert_eq!(script.requests().len(), 1);
    let stale = ion_session::ExecutionId {
        turn: old.turn(),
        ..target.clone()
    };
    assert!(matches!(
        session.resume(stale, Default::default()).await,
        Err(RuntimeError::Machine(
            ion_session::MachineError::StaleTurn {
                expected: TurnId(1),
                active: Some(TurnId(2))
            }
        ))
    ));
    assert!(!old.request_stop().await.unwrap());
    assert_eq!(session.recovery().await.unwrap(), Some(target.clone()));
    let mut observer = session.observe();
    let run = session
        .resume(target, Default::default())
        .await
        .unwrap()
        .unwrap();
    let end = session.wait_task(old.turn()).await.unwrap();
    assert_eq!(end, run.wait().await.unwrap());
    assert_eq!(end.turn, TurnId(2));
    assert_eq!(end.text, "answer");
    assert_eq!(end.outcome, TurnOutcome::Completed);
    // The optional summary was never dispatched. Resume directly from history.
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].messages.last().unwrap().parts.iter().any(
            |p| matches!(p,ContentPart::Text(t) if t.contains("next concrete unfinished step"))
        )
    );
    assert!(session.recovery().await.unwrap().is_none());
    let records = session.page(Seq(0), 128).await.unwrap();
    assert_eq!(
        records
            .iter()
            .filter_map(|r| match r.entry {
                Entry::TurnEnded { turn, .. } => Some(turn),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [TurnId(1), TurnId(2)]
    );
    session.close().await.unwrap();
    let mut settlements = Vec::new();
    while let Some(notice) = observer.recv().await {
        assert!(!matches!(notice, Notice::Lagged { .. }));
        if let Notice::TurnSettled {
            turn,
            outcome,
            rev,
            continuation,
        } = notice
        {
            settlements.push((turn, outcome, rev, continuation));
        }
    }
    assert_eq!(settlements, [(end.turn, end.outcome, end.rev, None)]);
}

#[tokio::test]
async fn delegation_ack_failure_fences_both_receipts() {
    for fault in [Some("delegated"), Some("agent_report"), None] {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tool = crate::fn_tool(
            ion_ai::ToolSpec {
                name: "launch".into(),
                description: "launch".into(),
                schema: serde_json::json!({"type":"object"}),
            },
            move |_: serde_json::Value, ctx: crate::ToolContext| {
                let tx = tx.clone();
                async move {
                    let launch = ctx
                        .delegate(crate::ChildSession::new("child"), |_, _| {
                            panic!("faulty formatter")
                        })
                        .await;
                    tx.send(launch.clone()).ok();
                    if let Ok(run) = launch {
                        let _ = run.wait().await;
                    }
                    Ok(crate::ToolOutput::default())
                }
            },
        );
        let script = Arc::new(ScriptedProvider::new([
            Response {
                parts: vec![ContentPart::ToolCall {
                    id: "l".into(),
                    name: "launch".into(),
                    args: serde_json::json!({}),
                    replay: None,
                }],
                stop: StopReason::ToolUse,
                ..answer("")
            },
            answer("child result"),
            answer("parent continued"),
        ]));
        let rt = Runtime::builder(script, model())
            .tools(vec![Arc::new(tool)])
            .build()
            .unwrap();
        let path = dir.path().join("parent.db");
        let session = rt.open_new(&path).await.unwrap();
        session
            .port
            .commit(move |s| {
                s.lose_ack = fault;
                Ok(())
            })
            .await
            .unwrap();
        let Admission::Started(run) = submit(&session).await else {
            panic!()
        };
        let received = match rx.recv().await.unwrap() {
            Err(err) => err,
            Ok(child) => child.wait().await.err().unwrap(),
        };
        if fault.is_some() {
            for err in [
                received,
                run.wait().await.unwrap_err(),
                session.close().await.unwrap_err(),
            ] {
                assert!(
                    matches!(
                        err,
                        RuntimeError::Journal(ion_session::JournalError::CommitUncertain(_))
                    ),
                    "{err}"
                );
            }
        } else {
            assert!(matches!(
                received,
                RuntimeError::Tool(crate::ToolError::Unknown(_))
            ));
            run.wait().await.unwrap();
            session.close().await.unwrap();
        }
        let reopened = rt.open_existing(&path).await.unwrap();
        let records = reopened.page(Seq(0), 64).await.unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r.entry, Entry::Delegated { .. }))
                .count(),
            1
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(
                    r.entry,
                    Entry::AgentReport {
                        status: ion_session::ToolStatus::Unknown,
                        ..
                    }
                ))
                .count(),
            usize::from(fault != Some("delegated"))
        );
        reopened.close().await.unwrap();
    }
}

#[tokio::test]
async fn lost_settlement_ack_returns_saved_answer_without_repeating_effects() {
    struct Append(PathBuf);
    impl crate::Tool for Append {
        fn spec(&self) -> ion_ai::ToolSpec {
            ion_ai::ToolSpec {
                name: "append".into(),
                description: "append".into(),
                schema: serde_json::json!({"type":"object"}),
            }
        }
        fn execute(&self, _: serde_json::Value, _: crate::ToolContext) -> crate::ToolFuture<'_> {
            Box::pin(async move {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.0)
                    .unwrap()
                    .write_all(b"x")
                    .unwrap();
                Ok(crate::ToolOutput {
                    model_view: "appended".into(),
                    ..Default::default()
                })
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("effects");
    let script = Arc::new(ScriptedProvider::new([
        Response {
            parts: vec![ContentPart::ToolCall {
                id: "a".into(),
                name: "append".into(),
                args: serde_json::json!({}),
                replay: None,
            }],
            stop: StopReason::ToolUse,
            usage: Some(Usage {
                input: 7,
                output: 2,
                cache_read: 2,
                cache_write: 1,
            }),
            response_id: None,
        },
        answer("saved answer"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(Append(file.clone()))])
        .build()
        .unwrap();
    let (session, old) = lose_end_ack(&rt, &dir.path().join("lost.db")).await;
    assert!(session.recovery().await.unwrap().is_none());
    let records = session.page(Seq(0), 128).await.unwrap();
    let entries: Vec<_> = records.iter().map(|r| &r.entry).collect();
    assert!(matches!(
        &entries[..],
        [
            ..,
            Entry::AssistantCommitted {
                turn: TurnId(1),
                ..
            },
            Entry::TurnEnded {
                turn: TurnId(1),
                ..
            }
        ]
    ));
    let expected = TurnSummary {
        turn: old.turn(),
        rev: records.last().unwrap().seq,
        text: "saved answer".into(),
        answer_start: Some(0),
        usage: Usage {
            input: 10,
            output: 3,
            cache_read: 2,
            cache_write: 1,
        },
        outcome: TurnOutcome::Completed,
    };
    assert_eq!(session.wait_task(old.turn()).await.unwrap(), expected);
    assert_eq!(session.wait(old.turn()).await.unwrap(), expected);
    assert_eq!(session.revision().await.unwrap(), expected.rev);
    session.close().await.unwrap();
    assert_eq!(script.requests().len(), 2);
    assert_eq!(std::fs::read(file).unwrap(), b"x");
}
