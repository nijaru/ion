use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::stream;
use ion_agent::{
    Admission, CloseMode, ContentPart, Entry, EventStream, ExecutionId, Notice, ReceiptStatus,
    RequestKey, Runtime, RuntimeError, ScriptedProvider, Seq, StreamEvent, Tool, ToolError,
    ToolOutput, ToolSpec, ToolStatus, TurnId, TurnOutcome, WallMs, fn_tool,
};
use ion_session::{Event, Journal, MachineError, SessionId, SqliteJournal, TurnMachine};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Notify, Semaphore, oneshot};

use super::{call, calls, input, model, say};

#[tokio::test]
async fn keyed_admissions_retry_without_dispatch_and_conflict() {
    let script = Arc::new(ScriptedProvider::new([say("once")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let key = RequestKey("unique".into());
    let a = s.submit_keyed(key.clone(), input("hello")).await.unwrap();
    let out = s.wait(a.turn()).await.unwrap();
    assert!(rt.profile().tools.specs().next().is_none());
    assert_eq!(out.text, "once");
    let b = s.submit_keyed(key.clone(), input("hello")).await.unwrap();
    assert!(
        matches!(&b, Admission::Existing { receipt, status } if receipt.turn == a.turn() && receipt.ended == Some(TurnOutcome::Completed) && status == &ReceiptStatus::Settled(TurnOutcome::Completed))
    );
    assert!(matches!(
        s.submit_keyed(key, input("changed")).await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(_)))
    ));
    assert_eq!(script.requests().len(), 1);
    assert!(script.requests()[0].tools.is_empty());
    s.close().await.unwrap();
}

#[tokio::test]
async fn dropped_wait_and_observer_leave_turn_running_and_lag_resyncs() {
    let (tx, rx) = oneshot::channel();
    let parts: Vec<_> = (0..128)
        .map(|i| call(&i.to_string(), "unit", json!({})))
        .collect();
    let a = Box::pin(stream::once(async move {
        rx.await.unwrap();
        Ok(StreamEvent::Done(calls(parts)))
    })) as EventStream;
    let b = Box::pin(stream::iter([Ok(StreamEvent::Done(calls(vec![call(
        "last",
        "unit",
        json!({}),
    )])))])) as EventStream;
    let c = Box::pin(stream::iter([Ok(StreamEvent::Done(say("finished")))])) as EventStream;
    let script = ScriptedProvider::from_streams([Ok(a), Ok(b), Ok(c)]);
    let tool = fn_tool(spec("unit"), |_: Value, _| async {
        Ok(ToolOutput::default())
    });
    let rt = Runtime::builder(script, model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let s = rt
        .open_or_create(dir.path().join("session.db"))
        .await
        .unwrap();
    let mut lag = s.observe();
    drop(s.observe());
    let h = s.history().unwrap();
    let turn = s.submit(input("work")).await.unwrap().turn();

    let mut wait = Box::pin(s.wait(turn));
    assert!(futures_util::poll!(&mut wait).is_pending());
    drop(wait);
    tx.send(()).unwrap();
    assert_eq!(s.wait(turn).await.unwrap().text, "finished");
    assert!(matches!(lag.recv().await, Some(Notice::Lagged { dropped }) if dropped > 0));
    let mut after = Seq(0);
    let mut n = 0;
    loop {
        let page = h.page(after, 17).unwrap();
        if page.is_empty() {
            break;
        }
        for rec in page {
            assert_eq!(rec.seq.0, after.0 + 1);
            after = rec.seq;
            if matches!(rec.entry, Entry::ToolResult { .. }) {
                n += 1;
            }
        }
    }
    assert_eq!(n, 129);
    assert_eq!(after, h.rev().unwrap());
    s.close().await.unwrap();
}

#[tokio::test]
async fn steer_reaches_next_request_and_dedupes_after_settlement() {
    let (tx, rx) = oneshot::channel();
    let a = Box::pin(stream::once(async {
        rx.await.unwrap();
        Ok(StreamEvent::Done(say("first")))
    })) as EventStream;
    let b = Box::pin(stream::iter([Ok(StreamEvent::Done(say("second")))])) as EventStream;
    let script = Arc::new(ScriptedProvider::from_streams([Ok(a), Ok(b)]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.submit(input("original")).await.unwrap().turn();
    let key = RequestKey("steer".into());
    assert_eq!(
        s.steer(turn, Some(key.clone()), input("again"))
            .await
            .unwrap(),
        Admission::Steered(turn)
    );
    tx.send(()).unwrap();
    let out = s.wait(turn).await.unwrap();
    assert_eq!(out.outcome, TurnOutcome::Completed);
    assert_eq!(out.text, "firstsecond");
    assert_eq!(out.usage.input, 6);
    let reqs = script.requests();
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[0].messages.contains(&input("again")));
    assert!(reqs[1].messages.contains(&input("again")));
    assert!(matches!(
        s.steer(turn, Some(key), input("again")).await.unwrap(),
        Admission::Existing { .. }
    ));
    s.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_joins_active_tool_and_skips_remaining_calls() {
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let join = Arc::new(Semaphore::new(0));
    let count = Arc::new(AtomicUsize::new(0));
    let tool = {
        let started = started.clone();
        let cancelled = cancelled.clone();
        let join = join.clone();
        let count = count.clone();
        fn_tool(spec("unit"), move |_: Value, ctx| {
            let started = started.clone();
            let cancelled = cancelled.clone();
            let join = join.clone();
            let count = count.clone();
            async move {
                if count.fetch_add(1, Ordering::Relaxed) != 0 {
                    return Err(ToolError::Failed("unexpected redispatch".into()));
                }
                started.notify_one();
                ctx.cancel.cancelled().await;
                cancelled.notify_one();
                join.acquire().await.unwrap().forget();
                Err(ToolError::Cancelled)
            }
        })
    };
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "unit", json!({"path":"hello.py"})),
            call("b", "unit", json!({})),
        ]),
        say("next turn"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let s = rt.open_new(&path).await.unwrap();
    let h = s.history().unwrap();
    let mut obs = s.observe();
    let run = s.submit(input("run")).await.unwrap();
    let turn = run.turn();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let mut intent = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match obs.recv().await.unwrap() {
                Notice::Committed(rec) if matches!(rec.entry, Entry::ToolIntent { .. }) => {
                    intent = true
                }
                Notice::Live { tail: live, .. }
                    if matches!(live.active_tools.as_slice(), [tool] if tool.occ.is_some() && tool.label == "unit: hello.py") =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(intent);
    assert_eq!(s.status().await.unwrap().1, Some(turn));
    let mut interrupt = Box::pin(s.interrupt());
    tokio::select! {
        x = &mut interrupt => panic!("settled without joining: {x:?}"),
        () = cancelled.notified() => {}
    }
    assert!(h.unfinished_turn().unwrap().unwrap().stopping);
    // The session already accepted a stop. A receipt cannot claim a second
    // stop, and neither acknowledgement means cleanup has joined.
    assert!(!run.request_stop().await.unwrap());
    assert!(futures_util::poll!(std::pin::pin!(run.wait())).is_pending());
    assert!(futures_util::poll!(&mut interrupt).is_pending());
    drop(interrupt);
    let mut interrupt = Box::pin(s.interrupt());
    assert!(futures_util::poll!(&mut interrupt).is_pending());
    join.add_permits(1);
    interrupt.await.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    let statuses: Vec<_> = h
        .page(Seq(0), 32)
        .unwrap()
        .into_iter()
        .filter_map(|rec| match rec.entry {
            Entry::ToolResult { status, .. } => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(statuses, [ToolStatus::Unknown, ToolStatus::Skipped]);
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(script.requests().len(), 1);
    s.close().await.unwrap();

    let s = rt.open_existing(&path).await.unwrap();
    assert!(s.recovery().await.unwrap().is_none());
    assert_eq!(s.prompt("continue").await.unwrap().text, "next turn");
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let results: Vec<_> = requests[1]
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|part| match part {
            ContentPart::ToolResult {
                call_id, is_error, ..
            } => Some((call_id.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(results, [("a", true), ("b", true)]);
    assert_eq!(count.load(Ordering::Relaxed), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn process_loss_during_unsafe_tool_preserves_receipt_and_evidence() {
    const CHILD: &str = "ION_TEST_CRASH_WORKSPACE";
    let child = std::env::var_os(CHILD);
    let dir;
    let root = match &child {
        Some(path) => std::path::Path::new(path),
        None => {
            dir = tempdir().unwrap();
            dir.path()
        }
    };
    let db = root.join("session.db");
    let workspace = root.join("workspace");
    let key = RequestKey("once".into());
    let crashing = child.is_some();
    let effect = root.join("effect");
    let tool = fn_tool(spec("once"), move |_: Value, _| {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&effect)
            .unwrap();
        file.write_all(b"x").unwrap();
        if crashing {
            // No destructors, journal close, or opportunity to publish the result.
            std::process::exit(73);
        }
        async { Ok(ToolOutput::default()) }
    });
    let runtime = |script| {
        Runtime::builder(script, model())
            .cwd(&workspace)
            .tools(vec![Arc::new(tool)])
            .build()
            .unwrap()
    };
    if crashing {
        let rt = runtime(Arc::new(ScriptedProvider::new([calls(vec![call(
            "a",
            "once",
            json!({}),
        )])])));
        let session = rt.open_new(&db).await.unwrap();
        let turn = session
            .submit_keyed(key, input("run"))
            .await
            .unwrap()
            .turn();
        panic!(
            "expected process loss, got {:?}",
            tokio::time::timeout(Duration::from_secs(5), session.wait(turn)).await
        );
    }

    std::fs::create_dir(&workspace).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "custody::process_loss_during_unsafe_tool_preserves_receipt_and_evidence",
        ])
        .env(CHILD, root)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    std::fs::remove_dir(&workspace).unwrap();
    let history = ion_session::SqliteHistory::open(&db).unwrap();
    let active = history.unfinished_turn().unwrap().unwrap();
    assert_eq!(active.pending_intents.len(), 1);
    let rev = history.rev().unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let script = Arc::new(ScriptedProvider::new([say("inspect before retrying")]));
    let session = runtime(script.clone()).open_existing(&db).await.unwrap();
    let duplicate = session.submit_keyed(key, input("run")).await.unwrap();
    assert!(
        matches!(duplicate,Admission::Existing {receipt,status:ReceiptStatus::PassiveNeedsRecovery} if receipt.turn==active.turn)
    );
    assert_eq!(history.rev().unwrap(), rev);
    assert!(script.requests().is_empty());
    let proof = session.recovery().await.unwrap().unwrap();
    let run = session
        .resume(proof, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
    session.close().await.unwrap();
    assert_eq!(std::fs::read(root.join("effect")).unwrap(), b"x");
    assert_eq!(script.requests().len(), 1);
    assert!(history.page(rev,32).unwrap().iter().any(|r|matches!(&r.entry,
        Entry::ToolResult{occ,status:ToolStatus::Unknown,..} if active.pending_intents.contains_key(occ))));
}

#[tokio::test]
async fn passive_reopen_requires_explicit_recovery_and_never_replays_unsafe_intent() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let count = Arc::new(AtomicUsize::new(0));
    let tool: Arc<dyn Tool> = {
        let count = count.clone();
        Arc::new(fn_tool(spec("once"), move |_: Value, _| {
            count.fetch_add(1, Ordering::Relaxed);
            async { Ok(ToolOutput::default()) }
        }))
    };
    let script = Arc::new(ScriptedProvider::new([say("Recovered.")]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![tool.clone()])
        .build()
        .unwrap();
    let mut db = SqliteJournal::open_new(&path, SessionId("process-loss".into())).unwrap();
    let start = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: input("run once"),
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(start.into_plan().unwrap()).unwrap();
    let t = db.head().unwrap().active.unwrap();
    let ev = Event::ModelDone {
        turn: t.turn,
        attempt: t.in_flight_attempt.unwrap(),
        rejected: Vec::new(),
        wall_ms: WallMs(2),
        resp: ion_ai::Response {
            usage: Some(ion_ai::Usage {
                input: 11,
                output: 2,
                ..Default::default()
            }),
            ..calls(vec![
                ContentPart::Text("Before. ".into()),
                call("a", "once", json!({})),
            ])
        },
    };
    let step = TurnMachine::step(&db.head().unwrap(), None, ev).unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    let steer = input("Check the effect before continuing.");
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Steer {
            turn: t.turn,
            key: None,
            input: steer.clone(),
            wall_ms: WallMs(3),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    tool.execute(
        json!({}),
        ion_agent::ToolContext::new(dir.path().into(), Default::default(), 1024),
    )
    .await
    .unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    drop(db);

    let s = rt.open_existing(&path).await.unwrap();
    let h = s.history().unwrap();
    let rev = h.rev().unwrap();
    assert!(script.requests().is_empty());
    assert_eq!(
        h.unfinished_turn().unwrap().unwrap().pending_intents.len(),
        1
    );
    let proof = ExecutionId {
        session_id: s.id().clone(),
        turn: t.turn,
        generation: t.generation,
    };
    assert_eq!(
        s.resume(proof, Default::default())
            .await
            .unwrap()
            .map(|run| run.turn()),
        Some(t.turn)
    );
    let summary = s.wait(t.turn).await.unwrap();
    assert_eq!(summary.outcome, TurnOutcome::Completed);
    assert_eq!(summary.text, "Before. Recovered.");
    assert_eq!((summary.usage.input, summary.usage.output), (14, 3));
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert!(h.page(rev, 32).unwrap().iter().any(|rec| matches!(
        rec.entry,
        Entry::ToolResult {
            status: ToolStatus::Unknown,
            ..
        }
    )));
    let requests = script.requests();
    assert_eq!(requests.len(), 1);
    let messages = &requests[0].messages;
    assert_eq!(messages.iter().filter(|m| **m == steer).count(), 1);
    assert_eq!(messages.last(), Some(&steer));
    let [
        ContentPart::ToolResult {
            call_id,
            is_error: true,
            text,
            ..
        },
    ] = messages[messages.len() - 2].parts.as_slice()
    else {
        panic!("expected tool result before steering: {messages:?}");
    };
    assert_eq!(call_id, "a");
    assert_eq!(text.matches("outcome unknown").count(), 1, "{text}");
    assert!(text.contains("verify before retrying"), "{text}");
    s.close().await.unwrap();
}

#[tokio::test]
async fn stop_and_join_closes_a_stream_and_releases_writer() {
    let script = Arc::new(ScriptedProvider::from_streams([
        Ok(Box::pin(stream::pending()) as EventStream),
        Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(say("next")))])) as EventStream),
    ]));
    let rt = Runtime::builder(script, model()).build().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let s = rt.open_or_create(&path).await.unwrap();
    let h = s.history().unwrap();
    assert_eq!(s.submit(input("stop")).await.unwrap().turn(), TurnId(1));
    s.close_with(CloseMode::StopAndJoin).await.unwrap();
    assert!(h.unfinished_turn().unwrap().is_none());
    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(
        s.wait(TurnId(1)).await.unwrap().outcome,
        TurnOutcome::Stopped
    );
    s.close().await.unwrap();
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

#[tokio::test]
async fn tool_can_only_cancel_its_own_token() {
    let count = Arc::new(AtomicUsize::new(0));
    let tool = fn_tool(spec("unit"), {
        let count = count.clone();
        move |_: Value, ctx| {
            let count = count.clone();
            async move {
                assert!(!ctx.cancel.is_cancelled());
                count.fetch_add(1, Ordering::Relaxed);
                ctx.cancel.cancel();
                Ok(ToolOutput::default())
            }
        }
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([
            calls(vec![
                call("a", "unit", json!({})),
                call("b", "unit", json!({})),
            ]),
            say("finished"),
        ]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert_eq!(s.prompt("run").await.unwrap().text, "finished");
    assert_eq!(count.load(Ordering::Relaxed), 2);
    s.close().await.unwrap();
}

#[tokio::test]
async fn compacted_context_retains_uncovered_turns_before_the_summary_record() {
    use ion_session::CommitPlan;

    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let script = Arc::new(ScriptedProvider::new([
        say("one"),
        say("two"),
        say("three"),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt("old").await.unwrap();
    let covered = s.history().unwrap().rev().unwrap();
    s.prompt("keep").await.unwrap();
    s.close().await.unwrap();
    let mut db = SqliteJournal::open_existing(&path).unwrap();
    let rev = db.head().unwrap().rev;
    db.commit(CommitPlan {
        expected_rev: rev,
        entries: vec![Entry::Compaction {
            covered_through: covered,
            summary: "current summary".into(),
            pinned: Vec::new(),
            recent: vec![],
            files: Default::default(),
            local_fallback: false,
            proof: None,
        }],
    })
    .unwrap();
    drop(db);
    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("now").await.unwrap();
    let reqs = script.requests();
    let msgs = &reqs[2].messages;
    assert!(msgs.contains(&input("keep")));
    assert!(msgs.contains(&input("now")));
    assert!(!msgs.contains(&input("old")));
    assert_eq!(
        msgs[0],
        input("Summary of earlier conversation:\ncurrent summary")
    );
    s.close().await.unwrap();
}
