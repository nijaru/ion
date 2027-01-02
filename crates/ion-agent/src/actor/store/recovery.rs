use super::*;
use crate::{
    Admission, MailKind, ReceiptStatus, Runtime, ScriptedProvider, Session, Tool, ToolContext,
    ToolError, ToolFuture,
};
use ion_ai::{
    ContentPart, Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason, Usage,
};
use ion_session::{Entry, RequestKey, TurnOutcome};

mod peer;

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

#[tokio::test]
async fn withdrawing_follow_ups_during_ack_preserves_the_committed_run() {
    let script = Arc::new(ScriptedProvider::new([answer("finished")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    let input = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("work".into())],
    };
    let key = RequestKey("accepted".into());
    let client = session.client();
    session
        .port
        .commit(move |store| {
            store.before_ack = Some(Box::new(move || client.cancel_follow_ups()));
            Ok(())
        })
        .await
        .unwrap();
    let ticket = session
        .enqueue_follow_up(Some(key.clone()), input.clone())
        .await;
    let Admission::Started(run) = ticket.admit().await.unwrap() else {
        panic!()
    };
    assert_eq!(run.wait().await.unwrap().text, "finished");

    // Cancel FIFO heads before handoff: the actor must still resolve known keys.
    for (key, existing) in [(key, true), (RequestKey("fresh".into()), false)] {
        let ticket = session.enqueue_follow_up(Some(key), input.clone()).await;
        session.cancel_follow_ups();
        let result = ticket.admit().await;
        if existing {
            assert!(matches!(result, Ok(Admission::Existing { .. })));
        } else {
            assert!(matches!(result, Err(RuntimeError::AdmissionCancelled)));
        }
    }
    // A guarded fresh submission still owns a stop racing its commit.
    let cancel = tokio_util::sync::CancellationToken::new();
    let signal = cancel.clone();
    session
        .port
        .commit(move |store| {
            store.before_ack = Some(Box::new(move || signal.cancel()));
            Ok(())
        })
        .await
        .unwrap();
    let run = session.submit_fresh(input, cancel).await.unwrap();
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Stopped);
    session.close().await.unwrap();
    assert_eq!(script.requests().len(), 1);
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
async fn lost_steering_ack_fences_claim_and_leaves_the_suffix_retractable() {
    use crate::{EventStream, StreamEvent};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lost-steer.db");
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let stream: EventStream = Box::pin(futures_util::stream::once(async move {
        entered.send(()).unwrap();
        wait.await.unwrap();
        Ok(StreamEvent::Done(answer("done")))
    }));
    let rt = Runtime::builder(ScriptedProvider::from_streams([Ok(stream)]), model())
        .build()
        .unwrap();
    let session = rt.open_new(&path).await.unwrap();
    session
        .port
        .commit(|s| {
            s.lose_ack = Some("steer_admitted");
            Ok(())
        })
        .await
        .unwrap();
    let Admission::Started(run) = submit(&session).await else {
        panic!()
    };
    started.await.unwrap();
    let draft = |text: &str| {
        session.queue_steer(
            run.turn(),
            Message {
                role: Role::User,
                parts: vec![ContentPart::Text(text.into())],
            },
        )
    };
    let mut first = draft("uncertain");
    let mut later = draft("still mine");
    release.send(()).unwrap();
    assert!(matches!(
        run.wait().await,
        Err(RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_)
        ))
    ));
    assert!(!first.withdraw());
    assert!(matches!(
        first.try_result(),
        Some(Err(RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_)
        )))
    ));
    assert!(later.withdraw());
    assert!(session.close().await.is_err());
    let reopened = rt.open_existing(path).await.unwrap();
    let records = reopened.page(Seq(0), 32).await.unwrap();
    let steers: Vec<_> = records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::SteerAdmitted { input, .. } => Some(input.text()),
            _ => None,
        })
        .collect();
    assert_eq!(steers, ["uncertain"]);
    reopened.close().await.unwrap();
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

fn messaging_runtime() -> (Runtime, tokio::sync::mpsc::UnboundedReceiver<ToolContext>) {
    struct Hold(tokio::sync::mpsc::UnboundedSender<ToolContext>);
    impl Tool for Hold {
        fn spec(&self) -> ion_ai::ToolSpec {
            ion_ai::ToolSpec {
                name: "hold".into(),
                description: String::new(),
                schema: serde_json::json!({"type":"object"}),
            }
        }
        fn receives_messages(&self) -> bool {
            true
        }
        fn execute(&self, _: serde_json::Value, ctx: ToolContext) -> ToolFuture<'_> {
            Box::pin(async move {
                let cancel = ctx.cancel.clone();
                self.0.send(ctx).unwrap();
                cancel.cancelled().await;
                Err(ToolError::Cancelled)
            })
        }
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let hold = Response {
        parts: vec![ContentPart::ToolCall {
            id: "test".into(),
            name: "hold".into(),
            args: serde_json::json!({}),
            replay: None,
        }],
        stop: StopReason::ToolUse,
        ..answer("")
    };
    let runtime = Runtime::builder(
        ScriptedProvider::new([hold.clone(), hold, answer("resumed")]),
        model(),
    )
    .tools(vec![Arc::new(Hold(tx))])
    .build()
    .unwrap()
    .with_agent_group(crate::AgentGroup::default());
    (runtime, rx)
}

#[tokio::test]
async fn effort_admission_rejects_a_stopping_worker_before_it_joins() {
    let (runtime, mut rx) = messaging_runtime();
    let parent = runtime.open_memory().await.unwrap();
    let _parent_run = submit(&parent).await;
    let supervisor = rx.recv().await.unwrap();
    let job = supervisor
        .delegate(
            crate::ChildSession {
                tools: Some(vec!["hold".into()]),
                ..crate::ChildSession::new("worker")
            },
            |_, _| crate::ToolOutput::default(),
        )
        .await
        .unwrap();
    let worker = rx.recv().await.unwrap();
    // Cross the caller's readiness check, then delay delivery until the
    // actor has committed the stop but the tool still owes cleanup.
    let client = job.started(&supervisor.cancel).await.unwrap();
    let hold = worker.scope.as_ref().unwrap().tracker().register().unwrap();
    job.set_effort(ion_ai::Effort::Low, &supervisor.cancel)
        .await
        .unwrap();
    job.request_stop();
    worker.cancel.cancelled().await;
    let result = client
        .set_effort_for(Some(job.id()), Some(ion_ai::Effort::High))
        .await;
    let status = client.status_detail().await.unwrap();
    drop(hold);
    job.wait().await.unwrap();
    parent
        .close_with(crate::CloseMode::StopAndJoin)
        .await
        .unwrap();
    assert!(status.running_turn().is_some());
    assert!(result.is_err(), "{result:?}");
    assert_eq!(status.effort, Some(ion_ai::Effort::Low));
}

#[tokio::test]
async fn busy_peer_does_not_consume_the_reply() {
    let (runtime, mut rx) = messaging_runtime();
    let parent = runtime.open_memory().await.unwrap();
    let worker = runtime.open_memory().await.unwrap();
    let _parent_run = submit(&parent).await;
    let sender = rx.recv().await.unwrap();
    let _worker_run = submit(&worker).await;
    let asker = rx.recv().await.unwrap();
    let to_parent = asker.peers().await.unwrap()[0].run;
    let to_worker = sender.peers().await.unwrap()[0].run;
    let question = asker
        .send_message(to_parent, MailKind::Question, "which branch?".into())
        .await
        .unwrap();
    let reply = MailKind::Reply {
        question: question.id.clone(),
    };

    // Hold every command slot without racing the worker's receive loop.
    let slots = worker
        .tx
        .try_reserve_many(worker.tx.max_capacity())
        .unwrap();
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sender.send_message(to_worker, reply.clone(), "main".into()),
    )
    .await
    .expect("delivery must not wait for command capacity");
    assert!(matches!(
        refused,
        Err(ToolError::Failed(reason)) if reason.contains("not admitted")
    ));
    drop(slots);
    sender
        .send_message(to_worker, reply.clone(), "main".into())
        .await
        .unwrap();
    assert_eq!(question.wait().await, crate::ReplyWait::Answered);
    assert!(matches!(
        sender
            .send_message(to_worker, reply, "duplicate".into())
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
    for session in [parent, worker] {
        session
            .close_with(crate::CloseMode::StopAndJoin)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn lost_message_ack_fences_only_the_uncertain_journal() {
    for (fault, received) in [("message_intent", false), ("agent_message", true)] {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from.db");
        let to = dir.path().join("to.db");
        let (runtime, mut rx) = messaging_runtime();
        let a = runtime.open_new(&from).await.unwrap();
        let b = runtime.open_new(&to).await.unwrap();
        let Admission::Started(one) = submit(&a).await else {
            panic!()
        };
        let sender = rx.recv().await.unwrap();
        let Admission::Started(two) = submit(&b).await else {
            panic!()
        };
        let _peer = rx.recv().await.unwrap();
        let (broken, healthy, failed, path) = if received {
            (b, a, two, to.clone())
        } else {
            (a, b, one, from.clone())
        };
        broken
            .port
            .commit(move |s| {
                s.lose_ack = Some(fault);
                Ok(())
            })
            .await
            .unwrap();
        let peer = sender.peers().await.unwrap()[0].run;
        let result = sender
            .send_message(peer, MailKind::Note { quiet: false }, "only once".into())
            .await;
        if received {
            assert!(matches!(result, Err(ToolError::Unknown(_))));
        } else {
            assert!(result.is_err());
        }
        // The sender's tool may still be waiting; drive it to its join.
        if !received {
            sender.cancel.cancel();
        }
        for err in [
            failed.wait().await.unwrap_err(),
            broken.close().await.unwrap_err(),
        ] {
            assert!(
                matches!(
                    err,
                    RuntimeError::Journal(ion_session::JournalError::CommitUncertain(_))
                ),
                "{err}"
            );
        }
        healthy
            .close_with(crate::CloseMode::StopAndJoin)
            .await
            .unwrap();
        let reopened = runtime.open_existing(&path).await.unwrap();
        let proof = reopened.recovery().await.unwrap().unwrap();
        reopened
            .resume(proof, tokio_util::sync::CancellationToken::new())
            .await
            .unwrap()
            .unwrap()
            .wait()
            .await
            .unwrap();
        reopened.close().await.unwrap();
        for (db, kind, n) in [
            (from, "message_intent", 1),
            (to, "agent_message", usize::from(received)),
        ] {
            let records = SqliteJournal::open_existing(&db)
                .unwrap()
                .all_records()
                .unwrap();
            assert_eq!(records.iter().filter(|r| r.entry.kind() == kind).count(), n);
        }
    }
}

#[tokio::test]
async fn manual_compaction_receipt_keeps_the_lost_ack() {
    let rt = Runtime::builder(
        ScriptedProvider::new([answer("first"), answer("summary")]),
        model(),
    )
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    session.prompt("first").await.unwrap();
    session
        .port
        .commit(|s| {
            s.lose_ack = Some("compaction");
            Ok(())
        })
        .await
        .unwrap();
    let receipt = session.start_compact(None).await.unwrap();
    let err = receipt.wait().await.unwrap_err();
    assert!(
        matches!(&err, RuntimeError::Journal(ion_session::JournalError::CommitUncertain(msg)) if msg.contains("compaction"))
    );
    assert_eq!(
        session.close().await.unwrap_err().to_string(),
        err.to_string()
    );
}

#[tokio::test]
async fn lost_reply_ack_recovers_the_object_without_another_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let args = serde_json::json!({"answer":[1,2,3]});
    let script = Arc::new(ScriptedProvider::new([Response {
        parts: vec![ContentPart::ToolCall {
            id: "a".into(),
            name: "finish".into(),
            args: args.clone(),
            replay: None,
        }],
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    }]));
    let tool = crate::fn_tool(
        ion_ai::ToolSpec {
            name: "finish".into(),
            description: String::new(),
            schema: serde_json::json!({"type":"object"}),
        },
        |args, _| async move {
            Ok(crate::ToolOutput {
                evidence: ion_session::ToolEvidence::final_reply(args),
                ..Default::default()
            })
        },
    )
    .with_replay(ion_session::ReplayPolicy::Idempotent);
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let (session, old) = lose_end_ack(&rt, &dir.path().join("reply.db")).await;
    assert!(session.recovery().await.unwrap().is_none());
    let saved = session.wait(old.turn()).await.unwrap();
    assert_eq!(saved.reply, Some(args));
    assert_eq!(saved.outcome, TurnOutcome::Completed);
    assert_eq!(script.requests().len(), 1);
    session.close().await.unwrap();
}

#[tokio::test]
async fn steering_during_reply_replaces_the_answer_live_and_on_reopen() {
    corrective_reply(true).await;
    corrective_reply(false).await;
}

async fn corrective_reply(succeeds: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steer.db");
    let script = Arc::new(ScriptedProvider::new(
        (1..=if succeeds { 2 } else { 1 }).map(|n| Response {
            parts: vec![ContentPart::ToolCall {
                id: format!("answer-{n}"),
                name: "reply".into(),
                args: serde_json::json!({"n":n}),
                replay: None,
            }],
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        }),
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let tool = crate::fn_tool(
        ion_ai::ToolSpec {
            name: "reply".into(),
            description: String::new(),
            schema: serde_json::json!({"type":"object"}),
        },
        move |args: serde_json::Value, _| {
            let tx = tx.clone();
            async move {
                if args["n"] == 1 {
                    let (release, wait) = tokio::sync::oneshot::channel();
                    tx.send(release).unwrap();
                    wait.await.unwrap();
                }
                Ok(crate::ToolOutput {
                    evidence: ion_session::ToolEvidence::final_reply(args),
                    ..Default::default()
                })
            }
        },
    );
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let session = rt.open_new(&path).await.unwrap();
    let Admission::Started(run) = submit(&session).await else {
        panic!()
    };
    let release = rx.recv().await.unwrap();
    let correction = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("use two".into())],
    };
    let rev = session.revision().await.unwrap();
    let mut draft = session.queue_steer(run.turn(), correction.clone());
    assert_eq!(session.revision().await.unwrap(), rev);
    assert!(draft.pending());
    release.send(()).unwrap();
    let end = run.wait().await.unwrap();
    assert!(!draft.withdraw());
    assert!(matches!(draft.try_result(), Some(Ok(()))));
    assert_eq!(end.reply, succeeds.then(|| serde_json::json!({"n":2})));
    assert_eq!(matches!(end.outcome, TurnOutcome::Failed(_)), !succeeds);
    assert_eq!(script.requests()[1].messages.last(), Some(&correction));
    session.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert_eq!(reopened.wait(end.turn).await.unwrap(), end);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn reply_before_lost_sibling_survives_batch_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("batch.db");
    let args = serde_json::json!({"answer":42});
    let script = Arc::new(ScriptedProvider::new([Response {
        parts: ["answer", "sibling"]
            .into_iter()
            .map(|name| ContentPart::ToolCall {
                id: name.into(),
                name: name.into(),
                args: args.clone(),
                replay: None,
            })
            .collect(),
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    }]));
    let spec = |name: &str| ion_ai::ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: serde_json::json!({"type":"object"}),
    };
    let reply = crate::fn_tool(spec("answer"), |args, _| async move {
        Ok(crate::ToolOutput {
            evidence: ion_session::ToolEvidence::final_reply(args),
            ..Default::default()
        })
    })
    .with_replay(ion_session::ReplayPolicy::Idempotent);
    let sibling = crate::fn_tool(spec("sibling"), |_: serde_json::Value, _| async move {
        panic!("unsafe sibling must not be released or replayed")
    });
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(reply), Arc::new(sibling)])
        .build()
        .unwrap();
    let s = rt.open_new(&path).await.unwrap();
    s.port
        .commit(|s| {
            s.lose_ack = Some("final_reply");
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        s.prompt("answer").await,
        Err(RuntimeError::Journal(
            ion_session::JournalError::CommitUncertain(_)
        ))
    ));
    assert!(s.close().await.is_err());
    let s = rt.open_existing(path).await.unwrap();
    let proof = s.recovery().await.unwrap().unwrap();
    let run = s.resume(proof, Default::default()).await.unwrap().unwrap();
    let end = run.wait().await.unwrap();
    assert_eq!(end.reply, Some(args));
    assert_eq!(script.requests().len(), 1);
    let rows = s.page(Seq(0), 64).await.unwrap();
    let occ = rows
        .iter()
        .find_map(|rec| match &rec.entry {
            Entry::ToolResult {
                tool,
                status: ion_session::ToolStatus::Unknown,
                occ,
                ..
            } if tool == "sibling" => Some(occ),
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(&end.outcome, TurnOutcome::Failed(reason) if reason.contains(&format!("{}:{}", occ.seq.0, occ.idx)))
    );
    assert_eq!(s.wait(end.turn).await.unwrap(), end);
    s.close().await.unwrap();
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
        operator_status: None,
        agent_error: None,
        turn: old.turn(),
        rev: records.last().unwrap().seq,
        text: "saved answer".into(),
        answer_start: Some(0),
        reply: None,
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
