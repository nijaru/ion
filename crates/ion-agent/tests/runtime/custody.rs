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
async fn recall_racing_a_boundary_partitions_the_drafts_exactly_once_on_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let (entered, ready) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let first: EventStream = Box::pin(stream::once(async {
        entered.send(()).unwrap();
        wait.await.unwrap();
        Ok(StreamEvent::Done(say("first")))
    }));
    let done = |s: &str| -> EventStream { Box::pin(stream::iter([Ok(StreamEvent::Done(say(s)))])) };
    let script = Arc::new(ScriptedProvider::from_streams([
        Ok(first),
        Ok(done("second")),
        Ok(done("after reopen")),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_new(&path).await.unwrap();
    let run = s.submit(input("original")).await.unwrap();
    ready.await.unwrap();
    let rev = s.revision().await.unwrap();
    let mut tickets: Vec<_> = (0..16)
        .map(|i| s.queue_steer(run.turn(), input(&format!("draft {i}"))))
        .collect();
    assert_eq!(s.revision().await.unwrap(), rev);
    assert!(tickets.iter().all(|t| t.pending()));
    assert!(tickets.pop().unwrap().withdraw());
    release.send(()).unwrap();
    // Recall from the back as soon as the first claim wins, without waiting
    // for a commit or assuming how many more the actor will have claimed.
    tokio::time::timeout(Duration::from_secs(3), async {
        while tickets[0].pending() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    while tickets.len() > 2 && tickets.last_mut().unwrap().withdraw() {
        tickets.pop();
    }
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
    for ticket in &mut tickets {
        assert!(!ticket.withdraw());
        assert!(matches!(ticket.try_result(), Some(Ok(()))));
    }
    let claimed: Vec<_> = (0..tickets.len()).map(|i| format!("draft {i}")).collect();
    let mut expected = vec!["original".to_owned(), "first".to_owned()];
    expected.extend(claimed.clone());
    let context = |i: usize| {
        script.requests()[i]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>()
    };
    assert_eq!(context(1), expected);
    s.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    let records = reopened.page(Seq(0), 64).await.unwrap();
    let mut transcript = ion_session::Transcript::new();
    let mut admitted = Vec::new();
    for r in &records {
        transcript.apply(r);
        if let Entry::SteerAdmitted { input, .. } = &r.entry {
            admitted.push(input.text());
        }
    }
    assert_eq!(admitted, claimed);
    expected.push("second".into());
    let text: Vec<_> = transcript
        .items()
        .iter()
        .filter_map(|item| {
            use ion_session::ItemKind::*;
            match &item.kind {
                User(m) | Assistant(m) | Steer(m) => Some(m.text()),
                _ => None,
            }
        })
        .collect();
    assert_eq!(text, expected);
    reopened.prompt("next").await.unwrap();
    expected.push("next".into());
    assert_eq!(context(2), expected);
    reopened.close().await.unwrap();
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
        .with_facts(|args| {
            args["path"]
                .as_str()
                .map_or(ion_session::ToolFacts::Other, |s| {
                    ion_session::ToolFacts::Label(s.into())
                })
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
    let sender = s.client();
    let peer = s.client();
    let mut obs = peer.observe();
    let run = sender.submit(input("run")).await.unwrap();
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
    drop(sender);
    assert_eq!(peer.status().await.unwrap().1, Some(turn));
    assert!(!h.unfinished_turn().unwrap().unwrap().stopping);
    let mut interrupt = Box::pin(peer.interrupt());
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum Finish {
    Success,
    Failure,
    Stop,
}

#[derive(Default)]
struct Cleanup {
    entered: Notify,
    release: Notify,
}

impl ion_agent::Hook for Cleanup {
    fn on_stop(&self, turn: TurnId) -> ion_agent::HookFuture<'_> {
        Box::pin(async move {
            assert_eq!(turn, TurnId(2));
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        })
    }
}

#[tokio::test]
async fn process_loss_during_unsafe_tool_preserves_receipt_and_evidence() {
    for finish in [Finish::Success, Finish::Failure, Finish::Stop] {
        tokio::time::timeout(Duration::from_secs(15), recover_edit(finish))
            .await
            .unwrap_or_else(|_| panic!("recovery timed out: {finish:?}"));
    }
}

const CHILD: &str = "ION_TEST_CRASH_WORKSPACE";

async fn crash_child(root: &std::path::Path, test: &str) {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env(CHILD, root)
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(73));
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("child did not reach the crash point: {test}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// A host with one registered database. A scan is only a wake hint; resume
// checks the identity again under writer custody.
fn scan(path: &std::path::Path) -> Option<ExecutionId> {
    let head = ion_session::SqliteHistory::open(path)
        .unwrap()
        .head()
        .unwrap();
    ExecutionId::current(&head)
}

#[tokio::test]
async fn host_rediscovers_unscheduled_admission() {
    let key = RequestKey("job".into());
    let steer = RequestKey("guidance".into());
    if let Some(path) = std::env::var_os(CHILD) {
        // No actor exists to race the crash cut. Exit with the writer live.
        let rt = Runtime::builder(ScriptedProvider::default(), model())
            .build()
            .unwrap();
        let mut db = SqliteJournal::open_new(
            std::path::Path::new(&path).join("session.db"),
            SessionId("job-session".into()),
        )
        .unwrap();
        let head = db.head().unwrap();
        for event in [
            Event::Submit {
                key: Some(key),
                input: input("begin"),
                authority: rt.profile().authority(),
                wall_ms: WallMs(1),
            },
            Event::Steer {
                turn: head.next_turn,
                key: Some(steer),
                input: input("be brief"),
                wall_ms: WallMs(2),
            },
            Event::Steer {
                turn: head.next_turn,
                key: Some(RequestKey("correction".into())),
                input: input("include the full diff"),
                wall_ms: WallMs(3),
            },
        ] {
            let step = TurnMachine::step(&db.head().unwrap(), None, event).unwrap();
            db.commit(step.into_plan().unwrap()).unwrap();
        }
        std::process::exit(73);
    }

    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    crash_child(
        dir.path(),
        "custody::host_rediscovers_unscheduled_admission",
    )
    .await;
    let supervise = async {
        let wake = scan(&path).unwrap();
        let duplicate = scan(&path).unwrap();
        let turn = wake.turn;
        let history = ion_session::SqliteHistory::open(&path).unwrap();
        let rev = history.rev().unwrap();
        assert!(history.unfinished_turn().unwrap().unwrap().steer_pending);

        let (release, gate) = oneshot::channel();
        let response = stream::once(async move {
            gate.await.unwrap();
            Ok(StreamEvent::Done(say("done")))
        });
        let script = Arc::new(ScriptedProvider::from_streams([Ok(
            Box::pin(response) as EventStream
        )]));
        let rt = Runtime::builder(script.clone(), model())
            .cwd(dir.path())
            .build()
            .unwrap();
        let s = rt.open_existing(&path).await.unwrap();
        assert!(matches!(
            rt.open_existing(&path).await,
            Err(RuntimeError::Journal(ion_session::JournalError::LeaseHeld))
        ));
        assert!(matches!(s.submit_keyed(key, input("begin")).await.unwrap(),
            Admission::Existing { receipt, status: ReceiptStatus::PassiveNeedsRecovery } if receipt.turn == turn));
        assert_eq!(history.rev().unwrap(), rev);
        let stale = ExecutionId {
            generation: wake.generation - 1,
            ..wake.clone()
        };
        assert!(matches!(
            s.resume(stale, Default::default()).await,
            Err(RuntimeError::Machine(MachineError::StaleGeneration))
        ));
        assert_eq!(history.rev().unwrap(), rev);
        let run = s.resume(wake, Default::default()).await.unwrap().unwrap();
        assert_eq!(run.turn(), turn);
        assert_eq!(scan(&path).unwrap().generation, duplicate.generation + 1);
        assert!(matches!(s.resume(duplicate, Default::default()).await,
            Err(RuntimeError::Machine(MachineError::TurnActive(t))) if t == turn));
        assert!(
            matches!(s.steer(turn, Some(steer), input("be brief")).await.unwrap(),
            Admission::Existing { receipt, .. } if receipt.turn == turn)
        );
        release.send(()).unwrap();
        assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
        s.close().await.unwrap();

        let requests = script.requests();
        assert_eq!(requests.len(), 1);
        // Retrying the older receipt must not move it after the correction.
        assert_eq!(
            requests[0].messages,
            [
                input("begin"),
                input("be brief"),
                input("include the full diff")
            ]
        );
        let settled = history.rev().unwrap();
        assert_eq!(scan(&path), None);
        assert_eq!(history.rev().unwrap(), settled);
        let records = history.page(Seq(0), 32).unwrap();
        assert_eq!(records.last().unwrap().seq, settled);
        let ends: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::TurnEnded { turn, outcome, .. } => Some((*turn, outcome.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(ends, [(turn, TurnOutcome::Completed)]);
    };
    tokio::time::timeout(Duration::from_secs(5), supervise)
        .await
        .expect("host wake timed out");
}

fn edit_runtime(
    root: &std::path::Path,
    crashing: bool,
    cleanup: Arc<Cleanup>,
    script: Arc<ScriptedProvider>,
) -> Runtime {
    let effect = root.join("effect");
    let tool = fn_tool(spec("edit"), move |_: Value, _| {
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
    Runtime::builder(script, model())
        .hooks(ion_agent::HookPipeline::new(vec![cleanup]))
        .cwd(root.join("workspace"))
        .compaction(ion_agent::CompactionPolicy {
            enabled: false,
            summarizer: Some(ion_agent::ResolvedModel::new(
                Arc::new(ScriptedProvider::new([say("Check the file.")])),
                model(),
            )),
            ..Default::default()
        })
        .tools(vec![Arc::new(ion_agent::CompactTool), Arc::new(tool)])
        .build()
        .unwrap()
}

async fn recover_edit(finish: Finish) {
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
    let cleanup = Arc::new(Cleanup::default());
    let runtime = |script| edit_runtime(root, crashing, cleanup.clone(), script);
    if crashing {
        let rt = runtime(Arc::new(ScriptedProvider::new([calls(vec![
            call(
                "schedule",
                "compact",
                json!({"continue_after_compaction":true}),
            ),
            call("change", "edit", json!({})),
        ])])));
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
    crash_child(
        root,
        "custody::process_loss_during_unsafe_tool_preserves_receipt_and_evidence",
    )
    .await;
    std::fs::remove_dir(&workspace).unwrap();
    let history = ion_session::SqliteHistory::open(&db).unwrap();
    let active = history.unfinished_turn().unwrap().unwrap();
    assert_eq!(active.pending_intents.len(), 1);
    let rev = history.rev().unwrap();
    let before = history.page(Seq(0), 32).unwrap();
    assert!(matches!(&before.last().unwrap().entry,
        Entry::ToolResult { tool, status: ToolStatus::Ok, compact: Some(req), .. }
        if tool == "compact" && req.continue_after_compaction));
    assert!(before.iter().any(|r| matches!(&r.entry,
        Entry::ToolIntent { tool, occ, replay: ion_session::ReplayPolicy::Unsafe, .. }
        if tool == "edit" && active.pending_intents.contains_key(occ))));
    assert_eq!(std::fs::read(root.join("effect")).unwrap(), b"x");
    std::fs::create_dir(&workspace).unwrap();
    let (entered, started) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let response = stream::once(async move {
        entered.send(()).unwrap();
        gate.await.unwrap();
        let mut response = say("inspect before retrying");
        if finish == Finish::Failure {
            response.stop = ion_agent::StopReason::ContentFilter;
        }
        Ok(StreamEvent::Done(response))
    });
    let script = Arc::new(ScriptedProvider::from_streams([Ok(
        Box::pin(response) as EventStream
    )]));
    let session = runtime(script.clone()).open_existing(&db).await.unwrap();
    let duplicate = session.submit_keyed(key, input("run")).await.unwrap();
    assert!(
        matches!(duplicate,Admission::Existing {receipt,status:ReceiptStatus::PassiveNeedsRecovery} if receipt.turn==active.turn)
    );
    assert_eq!(history.rev().unwrap(), rev);
    assert!(script.requests().is_empty());
    let proof = session.recovery().await.unwrap().unwrap();
    let observer = session.observe();
    let run = session
        .resume(proof.clone(), Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.turn(), active.turn);
    started.await.unwrap();
    drop(observer);
    assert!(matches!(
        TurnMachine::step(
            &history.head().unwrap(),
            None,
            Event::StopRequested {
                target: proof,
                wall_ms: WallMs(3)
            }
        ),
        Err(MachineError::StaleTurn { .. })
    ));
    let mut settlements = session.observe();
    let outcome = finish_successor(finish, &session, &run, &cleanup, release).await;
    session.close().await.unwrap();
    let mut ended = Vec::new();
    while let Some(notice) = settlements.recv().await {
        if let Notice::TurnSettled {
            turn,
            outcome,
            continuation,
            ..
        } = notice
        {
            ended.push((turn, outcome, continuation));
        }
    }
    assert_eq!(ended, [(TurnId(2), outcome, None)]);
    assert_eq!(std::fs::read(root.join("effect")).unwrap(), b"x");
    let requests = script.requests();
    assert_eq!(requests.len(), 1);
    let after = history.page(rev, 32).unwrap();
    let entries: Vec<_> = after.iter().map(|r| &r.entry).collect();
    assert!(matches!(entries.as_slice(), [
        Entry::TurnResumed { turn: TurnId(1), .. },
        Entry::ToolResult { occ, status: ToolStatus::Unknown, .. },
        Entry::TurnEnded { turn: TurnId(1), outcome: TurnOutcome::Completed, .. },
        Entry::TurnStarted { turn: TurnId(2), origin: ion_session::PromptOrigin::Continuation, input, .. },
        Entry::TurnResumed { turn: TurnId(2), .. }, ..
    ] if active.pending_intents.contains_key(occ) && requests[0].messages.last() == Some(input)));
    let prompt = requests[0].messages.last().unwrap();
    assert!(prompt.parts.iter().any(|p| matches!(p, ContentPart::Text(t)
        if t.contains("Tool outcome unknown") && t.contains("Verify"))));
    let tail = &entries[5..];
    assert!(tail.iter().any(|e| matches!(e, Entry::Compaction { .. })));
    assert!(matches!(
        tail.last(),
        Some(Entry::TurnEnded {
            turn: TurnId(2),
            ..
        })
    ));
    assert!(!tail[..tail.len() - 1].iter().any(|e| matches!(
        e,
        Entry::TurnStarted { .. }
            | Entry::TurnEnded { .. }
            | Entry::ToolIntent { .. }
            | Entry::ToolResult { .. }
    )));
}

async fn finish_successor(
    finish: Finish,
    session: &ion_agent::Session,
    run: &ion_agent::Run,
    cleanup: &Cleanup,
    release: oneshot::Sender<()>,
) -> TurnOutcome {
    let mut join = Box::pin(run.wait());
    assert!(futures_util::poll!(&mut join).is_pending());
    let mut queued = Box::pin(session.follow_up(input("dependent")));
    if finish != Finish::Success {
        assert!(futures_util::poll!(&mut queued).is_pending());
    }
    if finish == Finish::Stop {
        // On this current-thread runtime the first poll queues the request,
        // but the actor cannot acknowledge it until we yield. Abandon the reply.
        let mut stop = Box::pin(run.request_stop());
        assert!(futures_util::poll!(&mut stop).is_pending());
        drop(stop);
        cleanup.entered.notified().await;
        // Model completion itself can wait behind the stop hook.
        let stopping = session
            .history()
            .unwrap()
            .unfinished_turn()
            .unwrap()
            .unwrap();
        assert_eq!(stopping.turn, TurnId(2));
        assert!(stopping.stopping);
        assert!(!run.request_stop().await.unwrap());
        assert!(futures_util::poll!(&mut join).is_pending());
        assert!(futures_util::poll!(&mut queued).is_pending());
        cleanup.release.notify_one();
    } else {
        release.send(()).unwrap();
    }
    let out = join.await.unwrap();
    assert_eq!(out.turn, TurnId(2));
    match finish {
        Finish::Success => {
            assert_eq!(out.outcome, TurnOutcome::Completed);
            assert_eq!(out.text, "inspect before retrying");
        }
        Finish::Failure => assert!(matches!(out.outcome, TurnOutcome::Failed(_))),
        Finish::Stop => assert_eq!(out.outcome, TurnOutcome::Stopped),
    }
    if finish != Finish::Success {
        assert!(matches!(
            queued.await,
            Err(RuntimeError::AdmissionCancelled)
        ));
    }
    out.outcome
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
async fn drain_rejects_waiting_commands_but_keeps_the_interrupt_path_live() {
    tokio::time::timeout(Duration::from_secs(3), async {
        for interrupt_first in [true, false] {
            let rt = Runtime::builder(
                ScriptedProvider::from_streams([Ok(Box::pin(stream::pending()) as EventStream)]),
                model(),
            )
            .build()
            .unwrap();
            let owner = rt.open_memory().await.unwrap();
            let a = owner.client();
            let b = owner.client();
            let run = a.submit(input("hold")).await.unwrap();
            let head = a.enqueue_follow_up(None, input("head")).await;
            let mut queued = Box::pin(b.follow_up(input("queued")));
            assert!(futures_util::poll!(&mut queued).is_pending());
            let mut pending: Vec<_> = (0..128)
                .map(|_| Box::pin(a.submit(input("late"))))
                .collect();
            for request in &mut pending {
                assert!(futures_util::poll!(request).is_pending());
            }
            let mut stop = Box::pin(b.interrupt());
            if interrupt_first {
                assert!(futures_util::poll!(&mut stop).is_pending());
            }
            let mut drain = Box::pin(owner.close());
            assert!(futures_util::poll!(&mut drain).is_pending());
            for request in pending {
                assert!(matches!(request.await, Err(RuntimeError::Closed)));
            }
            assert!(matches!(
                queued.await,
                Err(RuntimeError::Closed | RuntimeError::AdmissionCancelled)
            ));
            assert!(matches!(
                head.admit().await,
                Err(RuntimeError::Closed | RuntimeError::AdmissionCancelled)
            ));
            assert!(stop.await.unwrap().cleanup_errors.is_empty());
            assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Stopped);
            assert!(drain.await.unwrap().cleanup_errors.is_empty());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn owner_loss_stops_the_run_while_clients_and_feeds_survive() {
    tokio::time::timeout(Duration::from_secs(3), async {
        for cancel_close in [false, true] {
            let rt = Runtime::builder(
                ScriptedProvider::from_streams([Ok(Box::pin(stream::pending()) as EventStream)]),
                model(),
            )
            .build()
            .unwrap();
            let dir = tempdir().unwrap();
            let path = dir.path().join("owner.db");
            let owner = rt.open_new(&path).await.unwrap();
            let client = owner.client();
            let run = client.submit(input("hold")).await.unwrap();
            let mut obs = client.observe();
            if cancel_close {
                let mut close = Box::pin(owner.close());
                assert!(futures_util::poll!(&mut close).is_pending());
                assert!(matches!(client.status().await, Err(RuntimeError::Closed)));
                drop(close);
            } else {
                drop(owner);
            }
            assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Stopped);
            while obs.recv().await.is_some() {}
            let reopened = rt.open_existing(&path).await.unwrap();
            assert!(matches!(client.status().await, Err(RuntimeError::Closed)));
            assert!(reopened.recovery().await.unwrap().is_none());
            reopened.close().await.unwrap();
        }
    })
    .await
    .unwrap();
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
async fn interrupt_reaches_a_command_before_it_signals_ready_and_joins_it() {
    let entered = Arc::new(Notify::new());
    let stopping = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let tool = fn_tool(spec("unit"), {
        let gates = (entered.clone(), stopping.clone(), release.clone());
        move |_: Value, ctx| {
            let (entered, stopping, release) = gates.clone();
            async move {
                ctx.start_command(Duration::ZERO, move |io| async move {
                    entered.notify_one();
                    io.stop.cancelled().await;
                    stopping.notify_one();
                    release.notified().await;
                    drop(io);
                    Err(ToolError::Cancelled)
                })
                .await
            }
        }
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("a", "unit", json!({}))]), say("next")]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let run = s.submit(input("launch")).await.unwrap();
        entered.notified().await;
        assert!(run.request_stop().await.unwrap());
        stopping.notified().await;
        let wait = run.wait();
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        release.notify_one();
        assert_eq!(wait.await.unwrap().outcome, TurnOutcome::Stopped);
        assert_eq!(s.prompt("again").await.unwrap().text, "next");
        s.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn abandoning_launch_before_receiving_an_id_stops_and_joins_the_worker() {
    let stopping = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let tool = fn_tool(spec("unit"), {
        let gates = (stopping.clone(), release.clone());
        move |_: Value, ctx| {
            let (stopping, release) = gates.clone();
            async move {
                let (tx, rx) = oneshot::channel();
                let launch = ctx.start_command(Duration::from_secs(60), move |io| async move {
                    let stop = io.stop.clone();
                    let _pipes = io.started();
                    tx.send(()).unwrap();
                    stop.cancelled().await;
                    stopping.notify_one();
                    release.notified().await;
                    Err(ToolError::Cleanup("worker cleanup failed".into()))
                });
                tokio::select! {
                    ready = rx => ready.unwrap(),
                    result = launch => panic!("unexpected launch result: {result:?}"),
                }
                Ok(ToolOutput::default())
            }
        }
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("a", "unit", json!({}))]), say("done")]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let run = s.submit(input("launch")).await.unwrap();
        tokio::select! {
            _ = stopping.notified() => {},
            result = run.wait() => panic!("settled before stopping the orphan: {result:?}"),
        }
        let mut wait = Box::pin(run.wait());
        assert!(futures_util::poll!(&mut wait).is_pending());
        release.notify_one();
        assert!(matches!(
            wait.await,
            Err(RuntimeError::Tool(ToolError::Cleanup(_)))
        ));
        assert_eq!(
            s.close().await.unwrap().cleanup_errors,
            ["worker cleanup failed"]
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn collecting_a_yielded_command_cannot_swallow_cleanup_failure() {
    let tool = fn_tool(spec("unit"), |_: Value, ctx| async move {
        let receipt = ctx
            .start_command(Duration::ZERO, |io| async move {
                let stop = io.stop.clone();
                let _pipes = io.started();
                stop.cancelled().await;
                Err(ToolError::Cleanup("command join failed".into()))
            })
            .await?;
        let id = receipt
            .model_view
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Running: command_id=")
            .unwrap();
        let result = ctx
            .interact_command(id, None, true, Duration::from_secs(5))
            .await;
        assert!(matches!(result, Err(ToolError::Cleanup(_))));
        Ok(ToolOutput::default())
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("a", "unit", json!({}))]), say("done")]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let run = s.submit(input("run")).await.unwrap();
    assert_eq!(s.wait(run.turn()).await.unwrap().text, "done");
    let result = run.wait().await;
    assert!(
        matches!(result, Err(RuntimeError::Tool(ToolError::Cleanup(_)))),
        "{result:?}"
    );
    assert_eq!(
        s.close().await.unwrap().cleanup_errors,
        ["command join failed"]
    );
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
        session: db.head().unwrap().session,
        expected_rev: rev,
        entries: vec![Entry::Compaction {
            covered_through: covered,
            summary: "current summary".into(),
            pinned: Vec::new(),
            recent: vec![],
            recent_inputs: vec![],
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
