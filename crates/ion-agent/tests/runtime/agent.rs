use super::{call, calls, input, model, say};
use ion_agent::*;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};

#[tokio::test]
async fn handoff_is_bounded_committed_history_not_a_prompt_or_a_binding() {
    let mut answer = say("public answer");
    answer.parts.push(ContentPart::Reasoning {
        text: "private reasoning".into(),
        sig: None,
        source: None,
    });
    let script = Arc::new(ScriptedProvider::new([answer, say("new reply")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let old = rt.open_memory().await.unwrap();
    assert_eq!(old.handoff_excerpt().await.unwrap(), None);
    old.prompt("🦀".repeat(5000)).await.unwrap();
    let excerpt = old.handoff_excerpt().await.unwrap().unwrap();
    assert_eq!(
        old.handoff_excerpt().await.unwrap().as_ref(),
        Some(&excerpt)
    );
    assert!(excerpt.len() < 9 * 1024 && excerpt.contains("🦀…"));
    assert!(excerpt.contains("public answer"));
    assert!(!excerpt.contains("private reasoning"));
    old.close().await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("destination.db");
    let new = rt.open_new(&path).await.unwrap();
    new.begin_conversation(Some(excerpt.clone())).await.unwrap();
    assert!(new.begin_conversation(None).await.is_err());
    assert_eq!(new.status().await.unwrap(), (Seq(2), None));
    let records = new.page(Seq(0), 8).await.unwrap();
    assert!(matches!(records[0].entry, Entry::Handoff { .. }));
    assert!(matches!(records[1].entry, Entry::ModelSelected { .. }));
    new.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert_eq!(
        reopened.handoff_excerpt().await.unwrap().as_ref(),
        Some(&excerpt)
    );
    assert_eq!(script.requests().len(), 1);
    reopened.prompt("next").await.unwrap();
    assert_eq!(
        script.requests()[1].messages,
        [input(&excerpt), input("next")]
    );
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn replay_stops_at_its_original_head_and_does_not_hold_the_writer() {
    let script = ScriptedProvider::new((0..6).map(|_| say("answer")));
    let rt = Runtime::builder(Arc::new(script), model()).build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replay.db");
    let session = rt.open_or_create(&path).await.unwrap();
    for _ in 0..4 {
        session.prompt("before").await.unwrap();
    }
    let after = Seq(1);
    let rows = session.page(after, 256).await.unwrap();
    assert!(rows.len() > 8);
    let mut replay = session.replay(after).await.unwrap();
    session.prompt("before first read").await.unwrap();
    let mut rows = rows.into_iter();
    assert_eq!(replay.next().await.unwrap(), rows.next());
    session.prompt("between pages").await.unwrap();
    for row in rows {
        assert_eq!(replay.next().await.unwrap(), Some(row));
    }
    assert_eq!(replay.next().await.unwrap(), None);

    let mut unread = session.replay(after).await.unwrap();
    timeout(Duration::from_secs(5), session.close())
        .await
        .unwrap()
        .unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert!(matches!(unread.next().await, Err(RuntimeError::Closed)));
    assert_eq!(replay.next().await.unwrap(), None);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn saved_and_memory_sessions_produce_equivalent_tool_history() {
    let script = Arc::new(ScriptedProvider::new(
        (0..2)
            .flat_map(|_| {
                [
                    calls(vec![call("c", "echo", json!({"n": 7}))]),
                    say("answer"),
                ]
            })
            .chain([say("again")]),
    ));
    let echo = fn_tool(
        ToolSpec {
            name: "echo".into(),
            description: "fixture".into(),
            schema: json!({"type":"object"}),
        },
        |args: Value, _| async move {
            Ok(ToolOutput {
                model_view: args.to_string(),
                ..Default::default()
            })
        },
    );
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(echo)])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("task.db");
    let session = rt.open_or_create(&path).await.unwrap();
    let result = session.prompt("echo seven").await.unwrap();
    let rows = session.page(Seq(0), 32).await.unwrap();
    let mut replay = session.follow(Seq(0));
    assert!(
        rows.iter()
            .any(|r| matches!(r.entry, Entry::ModelContext { change: None, .. }))
    );
    for row in &rows {
        assert_eq!(replay.next().await.unwrap(), Notice::Committed(row.clone()));
    }
    assert_eq!(session.history().unwrap().page(Seq(0), 32).unwrap(), rows);
    assert!(rt.open_existing(&path).await.is_err());

    let reference = rt.open_memory().await.unwrap();
    let expected = reference.prompt("echo seven").await.unwrap();
    assert_eq!(result.text, expected.text);
    assert_eq!(result.outcome, expected.outcome);
    let kinds = |records: Vec<Record>| records.iter().map(|r| r.entry.kind()).collect::<Vec<_>>();
    assert_eq!(
        kinds(rows),
        kinds(reference.page(Seq(0), 32).await.unwrap())
    );
    reference.close().await.unwrap();
    let req = script.requests();
    assert_eq!(req.len(), 4);
    assert_eq!(req[1].messages, req[3].messages);

    assert_eq!(session.prompt("follow up").await.unwrap().turn, TurnId(2));
    session.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert!(reopened.status().await.unwrap().0 > result.rev);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn steering_receipts_are_idempotent_and_late_delivery_cannot_change_the_next_turn() {
    use futures_util::stream;
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let first: EventStream = Box::pin(stream::once(async {
        entered.send(()).unwrap();
        wait.await.unwrap();
        Ok(StreamEvent::Done(say("initial")))
    }));
    let done =
        |text: &str| -> EventStream { Box::pin(stream::iter([Ok(StreamEvent::Done(say(text)))])) };
    let script = Arc::new(ScriptedProvider::from_streams([
        Ok(first),
        Ok(done("updated")),
        Ok(done("second")),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let run = s.submit(input("first")).await.unwrap();
    timeout(Duration::from_secs(3), ready)
        .await
        .unwrap()
        .unwrap();
    let turn = run.turn();
    let key = || Some(RequestKey("steer".into()));
    let late = s.steer(turn, None, input("too late"));
    s.steer(turn, key(), input("update")).await.unwrap();
    s.steer(turn, key(), input("update")).await.unwrap();
    assert!(matches!(
        s.steer(turn, key(), input("different")).await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(_)))
    ));
    release.send(()).unwrap();
    let end = run.wait().await.unwrap();
    assert_eq!(end.text, "initialupdated");
    let second = s.submit(input("another")).await.unwrap();
    assert!(late.await.is_err());
    second.wait().await.unwrap();
    s.steer(turn, key(), input("update")).await.unwrap();
    let rows = s.page(Seq(0), 64).await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row.entry, Entry::SteerAdmitted { .. }))
            .count(),
        1
    );
    assert_eq!(script.requests().len(), 3);
    s.close().await.unwrap();
}

#[tokio::test]
async fn attached_and_lagged_feeds_recover_the_paused_tail_after_replay() {
    use futures_util::stream;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let paused: EventStream = Box::pin(stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (Ok(event), rx))
    }));
    let prior = (0..72).map(|_| {
        let events: EventStream = Box::pin(stream::iter([Ok(StreamEvent::Done(say("ok")))]));
        Ok(events)
    });
    let script = ScriptedProvider::from_streams(prior.chain([Ok(paused)]));
    let rt = Runtime::builder(script, model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    timeout(Duration::from_secs(5), async {
        s.prompt("first").await.unwrap();
        let mut slow = s.follow(Seq(0));
        let first = s.status().await.unwrap().0;
        while slow.revision() < first {
            slow.next().await.unwrap();
        }
        // Overflow the live subscription, then leave two different snapshots
        // at the same revision in the retained broadcast window.
        for _ in 1..72 {
            s.prompt("more").await.unwrap();
        }
        let old = s.status().await.unwrap().0;
        let mut witness = s.follow(old);
        let run = s.submit(input("last")).await.unwrap();
        for (delta, expected) in [("one", "one"), (" two", "one two")] {
            tx.send(StreamEvent::TextDelta(delta.into())).await.unwrap();
            while !matches!(witness.next().await.unwrap(), Notice::Live { tail, .. } if tail.text == expected) {}
        }
        let rev = s.status().await.unwrap().0;
        let mut feeds = [s.follow(rev), s.follow(old), slow];
        for feed in &mut feeds {
            while feed.revision() < rev {
                for row in s.page(feed.revision(), 64).await.unwrap() {
                    assert_eq!(feed.next().await.unwrap(), Notice::Committed(row));
                }
            }
            let note = feed.next().await.unwrap();
            assert!(matches!(&note, Notice::Live { rev: at, turn, tail }
                if *at == rev && *turn == Some(run.turn()) && tail.text == "one two"), "{note:?}");
        }
        tx.send(StreamEvent::TextDelta(" three".into())).await.unwrap();
        for feed in &mut feeds {
            assert!(matches!(feed.next().await.unwrap(), Notice::Live { tail, .. } if tail.text == "one two three"));
        }
        tx.send(StreamEvent::Done(say("done"))).await.unwrap();
        run.wait().await.unwrap();
        for row in s.page(rev, 32).await.unwrap() {
            for feed in &mut feeds {
                assert_eq!(feed.next().await.unwrap(), Notice::Committed(row.clone()));
            }
        }
        s.close().await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn lagged_feed_catches_up_once_without_retaining_writer_or_stopping_work() {
    let rt = Runtime::builder(ScriptedProvider::new((0..72).map(|_| say("ok"))), model())
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lag.db");
    let s = rt.open_or_create(&path).await.unwrap();
    let mut feed = s.follow(Seq(0));
    // Queue the empty catch-up read before admission so lag occurs in live mode.
    let (first, answer) = tokio::join!(biased; feed.next(), s.prompt("first"));
    assert!(matches!(first.unwrap(), Notice::Committed(_)));
    assert_eq!(answer.unwrap().text, "ok");
    while feed.revision() < s.status().await.unwrap().0 {
        feed.next().await.unwrap();
    }
    // The first settlement notice is still queued before the second admission.
    assert_eq!(s.prompt("second").await.unwrap().text, "ok");
    while feed.revision() < s.status().await.unwrap().0 {
        assert!(matches!(
            feed.next().await.unwrap(),
            Notice::Committed(_) | Notice::Live { .. }
        ));
    }
    for _ in 2..72 {
        assert_eq!(s.prompt("more").await.unwrap().text, "ok");
    }
    let end = s.status().await.unwrap().0;
    timeout(Duration::from_secs(5), async {
        while feed.revision() < end {
            let before = feed.revision();
            if let Notice::Committed(rec) = feed.next().await.unwrap() {
                assert_eq!(rec.seq.0, before.0 + 1);
            }
        }
    })
    .await
    .unwrap();
    s.close().await.unwrap();
    let reopened = rt.open_existing(&path).await.unwrap();
    assert_eq!(reopened.status().await.unwrap().0, end);
    assert!(reopened.recovery().await.unwrap().is_none());
    drop(feed);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn cancelled_wait_keeps_custody_until_the_stopped_effect_joins() {
    stop_effect(false).await;
}

#[tokio::test]
async fn dropped_owner_holds_the_writer_until_tool_cleanup_finishes() {
    stop_effect(true).await;
}

async fn stop_effect(drop_owner: bool) {
    let entered = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let tool = fn_tool(
        ToolSpec {
            name: "hold".into(),
            description: "fixture".into(),
            schema: json!({"type":"object"}),
        },
        {
            let gate = (entered.clone(), stopped.clone(), release.clone());
            move |_: Value, ctx| {
                let (entered, stopped, release) = gate.clone();
                async move {
                    use std::io::Write;
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(ctx.cwd.join("receipts"))?
                        .write_all(b"x")?;
                    entered.notify_one();
                    ctx.cancel.cancelled().await;
                    stopped.notify_one();
                    release.notified().await;
                    Err(ToolError::Unknown("stopped after dispatch".into()))
                }
            }
        },
    );
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("one", "hold", json!({})),
            call("two", "hold", json!({})),
        ]),
        say("next"),
    ]));
    let dir = tempfile::tempdir().unwrap();
    let rt = Runtime::builder(script.clone(), model())
        .cwd(dir.path())
        .tools(vec![Arc::new(tool)])
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(
                Arc::new(ScriptedProvider::new([say("Work paused.")])),
                model(),
            )),
            ..Default::default()
        })
        .build()
        .unwrap();
    let path = dir.path().join("stop.db");
    let s = rt.open_or_create(&path).await.unwrap();
    let run = s.submit(input("hold")).await.unwrap();
    let s = timeout(Duration::from_secs(5), async {
        entered.notified().await;
        if drop_owner {
            let mut feed = s.follow(Seq(0));
            let client = s.client();
            let steering = client.steer(run.turn(), None, input("late"));
            drop(s);
            stopped.notified().await;
            assert!(matches!(
                rt.open_existing(&path).await,
                Err(RuntimeError::Journal(JournalError::LeaseHeld))
            ));
            release.notify_one();
            while feed.next().await.is_ok() {}
            let reopened = rt.open_existing(&path).await.unwrap();
            assert!(reopened.recovery().await.unwrap().is_none());
            assert!(matches!(steering.await, Err(RuntimeError::Closed)));
            return reopened;
        }
        run.request_stop().await.unwrap();
        stopped.notified().await;
        let rows = s.page(Seq(0), 32).await.unwrap();
        assert!(matches!(
            rows.last().unwrap().entry,
            Entry::TurnStopRequested { .. }
        ));
        release.notify_one();
        let end = run.wait().await.unwrap();
        assert_eq!(end.outcome, TurnOutcome::Stopped);
        s
    })
    .await
    .unwrap();
    let rows = s.page(Seq(0), 32).await.unwrap();
    let results: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult { status, .. } => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(results, [&ToolStatus::Unknown, &ToolStatus::Skipped]);
    s.close().await.unwrap();
    let session = rt.open_existing(&path).await.unwrap();
    assert_eq!(
        session.compact(None).await.unwrap(),
        CompactOutcome::Compacted
    );
    session.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(s.prompt("next").await.unwrap().text, "next");
    s.close().await.unwrap();
    assert_eq!(std::fs::read(dir.path().join("receipts")).unwrap(), b"x");
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let context = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(context.contains("Work paused."), "{context}");
    assert!(
        context.contains("hold (one): outcome unknown; verify before retrying"),
        "{context}"
    );
    assert!(context.contains("hold (two): skipped"), "{context}");
}

#[tokio::test]
async fn keyed_follow_up_retries_bypass_a_held_fifo_without_starting_work() {
    let script = Arc::new(ScriptedProvider::new([say("once"), say("unexpected")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let key = RequestKey("accepted".into());
    let Admission::Started(run) = s.submit_keyed(key.clone(), input("first")).await.unwrap() else {
        panic!("expected fresh run")
    };
    let turn = run.wait().await.unwrap().turn;
    let head = s.enqueue_follow_up(None, input("held")).await;
    let retry = |text| s.enqueue_follow_up(Some(key.clone()), input(text));
    let mut miss = Box::pin(s.enqueue_follow_up(Some(RequestKey("new".into())), input("new")));
    assert!(futures_util::poll!(&mut miss).is_pending());
    timeout(Duration::from_secs(2), async {
        let existing = retry("first").await.admit().await.unwrap();
        assert_eq!(existing.turn(), turn);
        assert!(matches!(
            existing,
            Admission::Existing {
                status: ReceiptStatus::Settled(TurnOutcome::Completed),
                ..
            }
        ));
        assert!(matches!(retry("different").await.admit().await,
            Err(RuntimeError::Machine(MachineError::KeyConflict(k))) if k == key));
    })
    .await
    .unwrap();
    assert!(futures_util::poll!(&mut miss).is_pending());
    drop(miss);
    drop(head);
    s.close().await.unwrap();
    assert_eq!(script.requests().len(), 1);
}

#[tokio::test]
async fn cancelling_follow_ups_rechecks_keys_after_a_miss_or_busy_reply() {
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let script = Arc::new(ScriptedProvider::from_streams([
        Ok(Box::pin(futures_util::stream::once(async move {
            release.notified().await;
            Ok(StreamEvent::Done(say("busy")))
        })) as EventStream),
        Ok(Box::pin(futures_util::stream::once(async {
            Ok(StreamEvent::Done(say("once")))
        })) as EventStream),
    ]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let active = s.submit(input("busy")).await.unwrap();
    let key = RequestKey("accepted".into());
    let head = s
        .enqueue_follow_up(Some(key.clone()), input("different"))
        .await;
    let mut busy = Box::pin(head.admit());
    let mut retry = Box::pin(s.enqueue_follow_up(Some(key.clone()), input("first")));
    assert!(futures_util::poll!(&mut busy).is_pending());
    assert!(futures_util::poll!(&mut retry).is_pending());
    // Drain both commands while the first turn is still active.
    s.page(Seq(0), 1).await.unwrap();
    assert!(futures_util::poll!(&mut busy).is_pending());
    gate.notify_one();
    active.wait().await.unwrap();

    let first = s.submit_keyed(key.clone(), input("first")).await.unwrap();
    s.wait_task(first.turn()).await.unwrap();
    assert!(futures_util::poll!(&mut retry).is_pending());
    s.cancel_follow_ups();
    let existing = retry.await.admit().await.unwrap();
    assert_eq!(existing.turn(), first.turn());
    assert!(matches!(existing, Admission::Existing { .. }));
    assert!(matches!(busy.await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(k))) if k == key));
    s.close().await.unwrap();
    assert_eq!(script.requests().len(), 2);
}

#[tokio::test]
async fn cancelling_queued_follow_ups_preserves_an_accepted_key() {
    let script = Arc::new(ScriptedProvider::new([say("once")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let key = RequestKey("accepted".into());
    let first = s.submit_keyed(key.clone(), input("first")).await.unwrap();
    s.wait_task(first.turn()).await.unwrap();

    let head = s.enqueue_follow_up(None, input("held")).await;
    let retry = s.enqueue_follow_up(Some(key), input("first"));
    let fresh = s.enqueue_follow_up(Some(RequestKey("fresh".into())), input("new"));
    s.cancel_follow_ups();
    timeout(Duration::from_secs(2), async {
        let existing = retry.await.admit().await.unwrap();
        assert_eq!(existing.turn(), first.turn());
        assert!(matches!(existing, Admission::Existing { .. }));
        assert!(matches!(
            fresh.await.admit().await,
            Err(RuntimeError::AdmissionCancelled)
        ));
    })
    .await
    .unwrap();
    drop(head);
    s.close().await.unwrap();
    assert_eq!(script.requests().len(), 1);
}

#[tokio::test]
async fn active_retry_bypasses_the_head_while_fresh_work_waits_for_release() {
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let first = futures_util::stream::once(async move {
        release.notified().await;
        Ok(StreamEvent::Done(say("first")))
    });
    let provider = Arc::new(ScriptedProvider::from_streams([
        Ok(Box::pin(first) as EventStream),
        Ok(Box::pin(futures_util::stream::once(async {
            Ok(StreamEvent::Done(say("next")))
        })) as EventStream),
    ]));
    let rt = Runtime::builder(provider.clone(), model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let key = RequestKey("active".into());
    let first = s.submit_keyed(key.clone(), input("first")).await.unwrap();
    timeout(Duration::from_secs(2), async {
        let mut head = Box::pin(s.follow_up(input("next")));
        assert!(futures_util::poll!(&mut head).is_pending());
        let retry = s
            .enqueue_follow_up(Some(key), input("first"))
            .await
            .admit()
            .await
            .unwrap();
        assert_eq!(retry.turn(), first.turn());
        assert!(matches!(
            retry,
            Admission::Existing {
                status: ReceiptStatus::Active,
                ..
            }
        ));
        // The lookup went through the same actor after the busy admission.
        assert!(futures_util::poll!(&mut head).is_pending());
        gate.notify_one();
        assert_eq!(head.await.unwrap().wait().await.unwrap().text, "next");
    })
    .await
    .unwrap();
    s.close().await.unwrap();
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn failed_work_withdraws_the_entire_dependent_queue_but_not_new_input() {
    for stop in [StopReason::MaxTokens, StopReason::ContentFilter] {
        let gate = Arc::new(Notify::new());
        let release = gate.clone();
        let first = futures_util::stream::once(async move {
            release.notified().await;
            let mut response = say("partial");
            response.stop = stop;
            Ok(StreamEvent::Done(response))
        });
        let provider = Arc::new(ScriptedProvider::from_streams([
            Ok(Box::pin(first) as EventStream),
            Ok(Box::pin(futures_util::stream::once(async {
                Ok(StreamEvent::Done(say("fresh")))
            })) as EventStream),
        ]));
        let rt = Runtime::builder(provider.clone(), model()).build().unwrap();
        let s = rt.open_memory().await.unwrap();
        let run = s.submit(input("first")).await.unwrap();
        {
            let mut head = Box::pin(s.follow_up(input("dependent")));
            let mut tail = Box::pin(s.follow_up(input("also dependent")));
            let delayed = s.follow_up(input("not polled"));
            assert!(futures_util::poll!(&mut head).is_pending());
            assert!(futures_util::poll!(&mut tail).is_pending());
            gate.notify_one();
            assert_ne!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
            for result in [head.await, tail.await, delayed.await] {
                assert!(matches!(result, Err(RuntimeError::AdmissionCancelled)));
            }
        }
        let fresh = s.follow_up(input("fresh")).await.unwrap();
        assert_eq!(fresh.wait().await.unwrap().text, "fresh");
        assert_eq!(provider.requests().len(), 2);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn competing_open_refuses_one_writer_and_shared_clients_survive_detach() {
    use futures_util::stream;
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let first: EventStream = Box::pin(stream::once(async {
        entered.send(()).unwrap();
        wait.await.unwrap();
        Ok(StreamEvent::Done(say("initial")))
    }));
    let next: EventStream = Box::pin(stream::iter([Ok(StreamEvent::Done(say("updated")))]));
    let script = Arc::new(ScriptedProvider::from_streams([Ok(first), Ok(next)]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.db");
    rt.open_new(&path).await.unwrap().close().await.unwrap();
    timeout(Duration::from_secs(5), async {
        let owner = match tokio::join!(rt.open_existing(&path), rt.open_existing(&path)) {
            (Ok(s), Err(RuntimeError::Journal(JournalError::LeaseHeld)))
            | (Err(RuntimeError::Journal(JournalError::LeaseHeld)), Ok(s)) => s,
            _ => panic!("expected one writer and one lease refusal"),
        };
        let session = owner.client();
        let peer = owner.client();
        let mut feed = session.follow(Seq(0));
        let run = session.submit(input("original")).await.unwrap();
        let turn = run.turn();
        assert!(matches!(feed.next().await.unwrap(), Notice::Committed(_)));
        let cursor = feed.revision();
        ready.await.unwrap();
        drop((feed, run, session));

        assert_eq!(
            peer.steer(turn, None, input("correction")).await.unwrap(),
            Admission::Steered(turn)
        );
        release.send(()).unwrap();
        let end = peer.wait_task(turn).await.unwrap();
        assert_eq!(end.text, "initialupdated");
        let requests = script.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].messages.contains(&input("correction")));

        let mut reconnect = peer.follow(cursor);
        let mut replay = peer.replay(cursor).await.unwrap();
        let mut corrections = 0;
        while let Some(row) = replay.next().await.unwrap() {
            corrections += usize::from(matches!(row.entry, Entry::SteerAdmitted { .. }));
            assert_eq!(reconnect.next().await.unwrap(), Notice::Committed(row));
        }
        assert_eq!(corrections, 1);
        owner.close().await.unwrap();
        assert!(matches!(
            peer.submit(input("stale")).await,
            Err(RuntimeError::Closed)
        ));
        let reopened = rt.open_existing(&path).await.unwrap();
        assert_eq!(reopened.revision().await.unwrap(), reconnect.revision());
        assert_eq!(reopened.wait_task(turn).await.unwrap(), end);
        reopened.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn run_stops_are_scoped_and_waits_do_not_own_execution() {
    let provider = ScriptedProvider::from_streams(
        (0..2).map(|_| Ok(Box::pin(futures_util::stream::pending()) as EventStream)),
    );
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.db");
    let s = rt.open_new(&path).await.unwrap();
    let first = s.submit(input("first")).await.unwrap();
    let mut wait = Box::pin(first.wait());
    assert!(futures_util::poll!(&mut wait).is_pending());
    drop(wait);
    assert!(first.request_stop().await.unwrap());
    let end = first.wait().await.unwrap();
    assert_eq!(end.outcome, TurnOutcome::Stopped);

    let second = s.submit(input("second")).await.unwrap();
    assert!(!first.request_stop().await.unwrap());
    assert_eq!(s.status().await.unwrap().1, Some(second.turn()));
    let wait = second.wait();
    drop(second);
    s.interrupt().await.unwrap();
    assert_eq!(wait.await.unwrap().outcome, TurnOutcome::Stopped);
    s.close().await.unwrap();
    let reopened = rt.open_existing(path).await.unwrap();
    assert_eq!(first.wait().await.unwrap(), end);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn one_join_follows_a_committed_continuation_without_a_synthetic_model_step() {
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![call(
            "c",
            "compact",
            json!({"continue_after_compaction":true}),
        )]),
        say("summary"),
        say("answer"),
        say("unrelated"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(CompactTool)])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("continuation.db");
    let s = rt.open_or_create(&path).await.unwrap();
    let key = RequestKey("req".into());
    let Admission::Started(run) = s.submit_keyed(key.clone(), input("finish")).await.unwrap()
    else {
        panic!("expected fresh run")
    };
    let end = run.wait().await.unwrap();
    assert_eq!((end.turn, end.text.as_str()), (TurnId(2), "answer"));
    let Admission::Existing { receipt, .. } = s.submit_keyed(key, input("finish")).await.unwrap()
    else {
        panic!("missing receipt")
    };
    assert_eq!(receipt.turn, TurnId(1));
    assert_eq!(script.requests().len(), 3);
    assert_eq!(s.prompt("next").await.unwrap().text, "unrelated");
    s.close().await.unwrap();

    let s = rt.open_existing(path).await.unwrap();
    assert_eq!(s.wait(receipt.turn).await.unwrap().turn, TurnId(1));
    assert_eq!(s.wait_task(receipt.turn).await.unwrap(), end);
    s.close().await.unwrap();
}
