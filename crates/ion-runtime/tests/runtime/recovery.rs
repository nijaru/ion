use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ion_core::{Event, Journal, MachineError, SessionId, SqliteJournal, TurnMachine, WallMs};
use ion_runtime::{
    CancellationToken, ReplayPolicy, RestoreTools, RestoredTools, Runtime, RuntimeError,
    ScriptedProvider, ToolOutput, ToolSpec, fn_tool,
};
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
    let mut db = SqliteJournal::open_new(path, SessionId("paused".into())).unwrap();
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
    db.commit(cut.plan.unwrap()).unwrap();
    db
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
                proof: snapshot.recovery().unwrap(),
                authority: rt.profile().authority(),
                wall_ms: WallMs(2),
            },
        )
        .unwrap();
        db.commit(cut.plan.unwrap()).unwrap();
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
        db.commit(cut.plan.unwrap()).unwrap();
        assert_eq!(db.head().unwrap().active.unwrap().pending_intents.len(), 1);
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
