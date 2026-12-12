use super::{call, calls, input, model, say};
use ion_runtime::*;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};

#[tokio::test]
async fn both_drivers_send_the_same_tool_history_and_can_exchange_a_journal() {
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
    let mut agent = Agent::saved(&rt, &path).await.unwrap();
    let result = agent.prompt("echo seven").await.unwrap();
    let rows = agent.page(Seq(0), 32).await.unwrap();
    agent.close().await.unwrap();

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

    let reopened = rt.open_existing(&path).await.unwrap();
    assert_eq!(reopened.prompt("follow up").await.unwrap().turn, TurnId(2));
    reopened.close().await.unwrap();
    let agent = Agent::existing(&rt, path).await.unwrap();
    assert!(agent.revision().await.unwrap() > result.rev);
    agent.close().await.unwrap();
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
    let mut agent = Agent::memory(&rt).await.unwrap();
    agent.start(Input::text("first")).unwrap();
    timeout(Duration::from_secs(3), ready)
        .await
        .unwrap()
        .unwrap();
    let turn = agent.active_turn().unwrap();
    let key = || Some(RequestKey("steer".into()));
    let late = agent.steer(turn, None, "too late");
    agent.steer(turn, key(), "update").await.unwrap();
    agent.steer(turn, key(), "update").await.unwrap();
    assert!(matches!(
        agent.steer(turn, key(), "different").await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(_)))
    ));
    release.send(()).unwrap();
    let Outcome::Finished(end) = agent.join().await.unwrap() else {
        panic!()
    };
    assert_eq!(end.text, "initialupdated");
    agent.start(Input::text("another")).unwrap();
    assert!(late.await.is_err());
    agent.join().await.unwrap();
    agent.steer(turn, key(), "update").await.unwrap();
    let rows = agent.page(Seq(0), 64).await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row.entry, Entry::SteerAdmitted { .. }))
            .count(),
        1
    );
    assert_eq!(script.requests().len(), 3);
    agent.close().await.unwrap();
}

#[tokio::test]
async fn lagged_feed_catches_up_once_without_retaining_writer_or_stopping_work() {
    let rt = Runtime::builder(ScriptedProvider::new((0..72).map(|_| say("ok"))), model())
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lag.db");
    let mut agent = Agent::saved(&rt, &path).await.unwrap();
    let mut feed = agent.follow(Seq(0));
    // Queue the empty catch-up read before admission so lag occurs in live mode.
    let (first, answer) = tokio::join!(biased; feed.next(), agent.prompt("first"));
    assert!(matches!(first.unwrap(), Notice::Committed(_)));
    assert_eq!(answer.unwrap().text, "ok");
    while feed.revision() < agent.revision().await.unwrap() {
        feed.next().await.unwrap();
    }
    for _ in 1..72 {
        assert_eq!(agent.prompt("more").await.unwrap().text, "ok");
    }
    let end = agent.revision().await.unwrap();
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
    agent.close().await.unwrap();
    let other = Runtime::builder(ScriptedProvider::new([]), model())
        .cwd(dir.path())
        .build()
        .unwrap();
    assert!(matches!(
        Agent::existing(&other, &path).await,
        Err(RuntimeError::InvalidConfig(_))
    ));
    let agent = Agent::existing(&rt, path).await.unwrap();
    assert_eq!(agent.revision().await.unwrap(), end);
    assert!(agent.recovery().await.unwrap().is_none());
    drop(feed);
    agent.close().await.unwrap();
}

#[tokio::test]
async fn cancelled_wait_keeps_custody_until_the_stopped_effect_joins() {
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
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let mut agent = Agent::memory(&rt).await.unwrap();
    agent.start(Input::text("hold")).unwrap();
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            end = agent.join() => panic!("early completion: {end:?}"),
            () = entered.notified() => {}
        }
        agent.stop();
        stopped.notified().await;
        assert!(agent.start(Input::text("too early")).is_err());
        let rows = agent.page(Seq(0), 32).await.unwrap();
        assert!(matches!(
            rows.last().unwrap().entry,
            Entry::TurnStopRequested { .. }
        ));
        release.notify_one();
        let Outcome::Finished(end) = agent.join().await.unwrap() else {
            panic!("missing settlement")
        };
        assert_eq!(end.outcome, TurnOutcome::Stopped);
    })
    .await
    .unwrap();
    let rows = agent.page(Seq(0), 32).await.unwrap();
    let results: Vec<_> = rows
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::ToolResult { status, .. } => Some(status),
            _ => None,
        })
        .collect();
    assert_eq!(results, [&ToolStatus::Unknown, &ToolStatus::Skipped]);
    assert_eq!(agent.prompt("next").await.unwrap().text, "next");
    agent.close().await.unwrap();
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
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .max_steps(1)
        .tools(vec![Arc::new(CompactTool)])
        .build()
        .unwrap();
    let mut agent = Agent::memory(&rt).await.unwrap();
    let keyed = || Input::Prompt {
        key: Some(RequestKey("req".into())),
        message: input("finish"),
    };
    agent.start(keyed()).unwrap();
    let Outcome::Finished(end) = agent.join().await.unwrap() else {
        panic!("missing settlement")
    };
    assert_eq!((end.turn, end.text.as_str()), (TurnId(2), "answer"));
    agent.start(keyed()).unwrap();
    let Outcome::Existing(receipt) = agent.join().await.unwrap() else {
        panic!("missing receipt")
    };
    assert_eq!(receipt.turn, TurnId(1));
    assert_eq!(script.requests().len(), 3);
    agent.close().await.unwrap();
}
