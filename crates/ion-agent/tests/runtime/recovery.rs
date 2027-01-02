use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ion_agent::{
    CancellationToken, ReplayPolicy, RestoreTools, RestoredTools, Runtime, RuntimeError,
    ScriptedProvider, ToolOutput, ToolSpec, fn_tool,
};
use ion_session::{Event, Journal, MachineError, SessionId, SqliteJournal, TurnMachine, WallMs};
use serde_json::{Value, json};
use tokio::{sync::Notify, time::timeout};

use super::{call, calls, input, model, say};

#[derive(Default)]
struct Gated {
    entered: Notify,
    cancelled: Notify,
    joined: Notify,
}

impl RestoreTools for Gated {
    fn restore(&self, _: Vec<String>, cancel: CancellationToken) -> RestoredTools<'_> {
        Box::pin(async move {
            self.entered.notify_one();
            cancel.cancelled().await;
            self.cancelled.notify_one();
            self.joined.notified().await;
            Ok(Vec::new())
        })
    }
}

fn interrupted(rt: &Runtime, path: &std::path::Path) -> SqliteJournal {
    let mut db = SqliteJournal::open_new_in(
        path,
        SessionId("paused".into()),
        rt.profile().cwd().to_str(),
    )
    .unwrap();
    let cut = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: input("pending"),
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(cut.into_plan().unwrap()).unwrap();
    db
}

#[tokio::test]
async fn resume_rejects_foreign_sessions_before_and_after_settlement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paused.db");
    let rt = Runtime::builder(ScriptedProvider::new([say("recovered")]), model())
        .build()
        .unwrap();
    drop(interrupted(&rt, &path));
    let s = rt.open_existing(&path).await.unwrap();
    let target = s.recovery().await.unwrap().unwrap();
    let mut foreign = target.clone();
    foreign.session_id = SessionId("foreign".into());
    let reject_foreign = || async {
        assert!(matches!(
            s.resume(foreign.clone(), Default::default()).await,
            Err(RuntimeError::Machine(MachineError::InvalidEvent(_)))
        ));
    };
    reject_foreign().await;
    assert_eq!(s.recovery().await.unwrap(), Some(target.clone()));
    let run = s
        .resume(target.clone(), Default::default())
        .await
        .unwrap()
        .unwrap();
    run.wait().await.unwrap();
    reject_foreign().await;
    assert!(
        s.resume(target, Default::default())
            .await
            .unwrap()
            .is_none()
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn scheduled_recovery_can_stop_before_and_after_admission_without_polling_join() {
    use ion_agent::{EventStream, TurnOutcome};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paused.db");
    let entered = Arc::new(Notify::new());
    let ready = entered.clone();
    let stream: EventStream = Box::pin(futures_util::stream::once(async move {
        ready.notify_one();
        std::future::pending().await
    }));
    let rt = Runtime::builder(ScriptedProvider::from_streams([Ok(stream)]), model())
        .build()
        .unwrap();
    drop(interrupted(&rt, &path));
    let s = rt.open_existing(&path).await.unwrap();
    let proof = s.recovery().await.unwrap().unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        s.resume(proof.clone(), cancelled).await,
        Err(RuntimeError::RecoveryCancelled)
    ));
    assert_eq!(s.recovery().await.unwrap(), Some(proof.clone()));

    let run = s
        .resume(proof, CancellationToken::new())
        .await
        .unwrap()
        .expect("expected a recovered run");
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    run.request_stop().await.unwrap();
    let end = timeout(Duration::from_secs(5), run.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(end.outcome, TurnOutcome::Stopped);
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_snapshot_cannot_recover_a_later_generation_of_the_same_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paused.db");
    let script = Arc::new(ScriptedProvider::new([say("must not request")]));
    let rt = Runtime::builder(script.clone(), model())
        .build()
        .unwrap()
        .with_tool_restorer(Arc::new(Gated::default()));
    drop(interrupted(&rt, &path));
    let s = rt.open_existing(&path).await.unwrap();
    let snapshot = s.status_detail().await.unwrap();
    s.close().await.unwrap();
    {
        // Lose custody again after committing recovery but before dispatch.
        let mut db = SqliteJournal::open_existing(&path).unwrap();
        let cut = TurnMachine::step(
            &db.head().unwrap(),
            None,
            Event::Resume {
                target: snapshot.recovery().unwrap(),
                authority: rt.profile().authority(),
                wall_ms: WallMs(2),
            },
        )
        .unwrap();
        db.commit(cut.into_plan().unwrap()).unwrap();
    }

    let s = rt.open_existing(&path).await.unwrap();
    let before = s.status_detail().await.unwrap();
    assert_eq!(before.active_turn(), snapshot.active_turn());
    assert_eq!(before.generation(), Some(2));
    assert!(matches!(
        timeout(
            Duration::from_secs(5),
            s.resume(snapshot.recovery().unwrap(), Default::default())
        )
        .await
        .unwrap(),
        Err(RuntimeError::Machine(MachineError::StaleGeneration))
    ));
    assert_eq!(s.status_detail().await.unwrap(), before);
    s.close().await.unwrap();
    assert!(script.requests().is_empty());
}

fn commit_intent(db: &mut SqliteJournal) {
    let head = db.head().unwrap();
    let active = head.active.as_ref().unwrap();
    let cut = TurnMachine::step(
        &head,
        None,
        Event::ModelDone {
            turn: active.turn,
            attempt: active.in_flight_attempt.unwrap(),
            resp: calls(vec![call("1", "effect", json!({}))]),
            rejected: vec![],
            wall_ms: WallMs(2),
        },
    )
    .unwrap();
    db.commit(cut.into_plan().unwrap()).unwrap();
    assert_eq!(db.head().unwrap().active.unwrap().pending_intents.len(), 1);
}

#[tokio::test]
async fn durable_stop_settles_offline_without_replaying_a_tool() {
    use ion_agent::{
        Entry, ExecutionId, ModelProvider, Request, Seq, StreamFuture, ToolStatus, TurnOutcome,
    };
    struct Offline;
    impl ModelProvider for Offline {
        fn available(&self) -> bool {
            false
        }
        fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
            panic!("stopped turn cannot infer")
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stopping.db");
    let tool = fn_tool(
        ToolSpec {
            name: "effect".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |_: Value, _| async { panic!("stopped turn cannot replay tools") },
    )
    .with_replay(ReplayPolicy::Idempotent);
    let rt = Runtime::builder(Offline, model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let mut db = interrupted(&rt, &path);
    commit_intent(&mut db);
    let head = db.head().unwrap();
    let stop = TurnMachine::step(
        &head,
        None,
        Event::StopRequested {
            target: ExecutionId::current(&head).unwrap(),
            wall_ms: WallMs(3),
        },
    )
    .unwrap();
    db.commit(stop.into_plan().unwrap()).unwrap();
    assert!(db.head().unwrap().active.unwrap().stopping);
    drop(db);
    let s = rt.open_existing(&path).await.unwrap();
    let status = s.status_detail().await.unwrap();
    assert!(status.passive());
    assert_eq!(status.stopping_turn(), None);
    let proof = s.recovery().await.unwrap().unwrap();
    let run = s.resume(proof, Default::default()).await.unwrap().unwrap();
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Stopped);
    s.close().await.unwrap();
    let s = rt.open_existing(path).await.unwrap();
    assert!(s.recovery().await.unwrap().is_none());
    let records = s.page(Seq(0), 32).await.unwrap();
    assert_eq!(
        records
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::ToolResult { status, .. } => Some(*status),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [ToolStatus::Unknown]
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn refusing_a_retry_does_not_resolve_the_previous_effect() {
    use ion_agent::{
        Entry, Hook, HookDecision, HookFuture, HookPipeline, PreToolCall, Seq, ToolStatus,
    };
    struct Deny;
    impl Hook for Deny {
        fn pre_tool<'a>(&'a self, _: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
            Box::pin(async { Ok(HookDecision::Deny("retry denied".into())) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retry.db");
    let tool = fn_tool(
        ToolSpec {
            name: "effect".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |_: Value, _| async { panic!("retry was denied") },
    )
    .with_replay(ReplayPolicy::Idempotent);
    let script = Arc::new(ScriptedProvider::new([say("checked")]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .hooks(HookPipeline::new(vec![Arc::new(Deny)]))
        .build()
        .unwrap();
    let mut db = interrupted(&rt, &path);
    commit_intent(&mut db);
    drop(db);
    let s = rt.open_existing(&path).await.unwrap();
    let proof = s.status_detail().await.unwrap().recovery().unwrap();
    let run = s.resume(proof, Default::default()).await.unwrap().unwrap();
    run.wait().await.unwrap();
    assert!(s.page(Seq(0), 32).await.unwrap().iter().any(|r| matches!(
        &r.entry, Entry::ToolResult { status: ToolStatus::Unknown, model_view, .. } if model_view.contains("retry denied")
    )));
    assert!(script.requests()[0].messages.iter().flat_map(|m| &m.parts).any(|p| matches!(
        p, ion_agent::ContentPart::ToolResult { text, .. } if text.contains("verify before retrying")
    )));
    s.close().await.unwrap();
}

async fn cancel_during_restore(interrupt: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paused.db");
    let script = Arc::new(ScriptedProvider::new([say("must not request")]));
    let gated = Arc::new(Gated::default());
    let count = Arc::new(AtomicUsize::new(0));
    let tool = fn_tool(
        ToolSpec {
            name: "effect".into(),
            description: "fixture".into(),
            schema: json!({"type": "object"}),
        },
        {
            let count = count.clone();
            move |_: Value, _| {
                count.fetch_add(1, Ordering::Relaxed);
                async { Ok(ToolOutput::default()) }
            }
        },
    )
    .with_replay(ReplayPolicy::Idempotent);
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .cwd(dir.path())
        .build()
        .unwrap()
        .with_tool_restorer(gated.clone());
    let mut db = interrupted(&rt, &path);
    if interrupt {
        commit_intent(&mut db);
    }
    drop(db);
    let s = rt.open_existing(&path).await.unwrap();
    let before = s.status_detail().await.unwrap();
    let cancel = CancellationToken::new();
    let proof = before.recovery().unwrap();
    let (out, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(s.resume(proof, cancel.clone()), async {
            gated.entered.notified().await;
            if interrupt {
                let mut stop = std::pin::pin!(s.interrupt());
                tokio::select! {
                    () = gated.cancelled.notified() => {},
                    out = &mut stop => panic!("interrupt returned before restoration joined: {out:?}"),
                }
                assert!(futures_util::poll!(&mut stop).is_pending());
                gated.joined.notify_one();
                assert!(stop.await.unwrap().cleanup_errors.is_empty());
            } else {
                cancel.cancel();
                gated.cancelled.notified().await;
                gated.joined.notify_one();
            }
        })
    }).await.unwrap();
    assert!(matches!(out, Err(RuntimeError::RecoveryCancelled)));
    assert_eq!(s.status_detail().await.unwrap(), before);
    s.close().await.unwrap();
    assert!(script.requests().is_empty());
    assert_eq!(count.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn interrupt_cancels_and_joins_passive_tool_restoration() {
    cancel_during_restore(true).await;
}

#[tokio::test]
async fn cancelled_restoration_cannot_resume_even_if_discovery_returns_success() {
    cancel_during_restore(false).await;
}
