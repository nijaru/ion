#[cfg(unix)]
use std::{sync::Arc, time::Duration};

#[cfg(unix)]
#[tokio::test]
async fn racing_and_late_waits_report_fencing() {
    use futures_util::stream;
    use ion_agent::{
        EventStream, JournalError, Runtime, RuntimeError, ScriptedProvider, StreamEvent,
    };
    use tokio::sync::oneshot;

    use super::{input, model, say};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let (tx, rx) = oneshot::channel();
    let script = Arc::new(ScriptedProvider::from_streams([Ok(
        Box::pin(stream::once(async move {
            rx.await.unwrap();
            Ok(StreamEvent::Done(say("finish")))
        })) as EventStream,
    )]));
    let rt = Runtime::builder(script, model()).build().unwrap();
    let session = rt.open_or_create(&path).await.unwrap();
    let turn = session.submit(input("begin")).await.unwrap().turn();

    let mut observer = session.observe();
    let mut live = session.follow(ion_agent::Seq(0));
    let mut replay = session.follow(ion_agent::Seq(0));
    let rev = session.status().await.unwrap().0;
    while live.revision() < rev {
        live.next().await.unwrap();
    }
    let mut waiter = Box::pin(session.wait(turn));
    assert!(futures_util::poll!(&mut waiter).is_pending());
    let moved = dir.path().join("moved.db");
    std::fs::rename(&path, &moved).unwrap();
    assert!(matches!(
        ion_session::SqliteJournal::open_existing(&moved),
        Err(JournalError::LeaseHeld)
    ));
    tx.send(()).unwrap();

    let first = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap();
    assert!(matches!(
        first,
        Err(RuntimeError::Journal(JournalError::Fenced))
    ));
    assert!(matches!(
        session.wait(turn).await,
        Err(RuntimeError::Journal(JournalError::Fenced))
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while observer.recv().await.is_some() {}
    })
    .await
    .unwrap();
    assert!(matches!(
        session.terminal_error(),
        Some(RuntimeError::Journal(JournalError::Fenced))
    ));
    assert!(matches!(
        session.close().await,
        Err(RuntimeError::Journal(JournalError::Fenced))
    ));
    for feed in [&mut live, &mut replay] {
        let err = loop {
            if let Err(err) = feed.next().await {
                break err;
            }
        };
        assert!(
            matches!(err, RuntimeError::Journal(JournalError::Fenced)),
            "{err}"
        );
    }
}

#[tokio::test]
async fn read_traffic_cannot_starve_completion_or_interrupt() {
    use futures_util::stream;
    use ion_agent::{EventStream, Runtime, ScriptedProvider, StreamEvent, TurnOutcome};
    use std::time::Duration;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    use super::{input, model, say};

    for interrupt in [false, true] {
        let (tx, rx) = oneshot::channel();
        let provider = ScriptedProvider::from_streams([Ok(Box::pin(stream::once(async move {
            rx.await.unwrap();
            Ok(StreamEvent::Done(say("done")))
        })) as EventStream)]);
        let rt = Runtime::builder(provider, model()).build().unwrap();
        let s = rt.open_memory().await.unwrap();
        let turn = s.submit(input("test")).await.unwrap().turn();
        let stop = CancellationToken::new();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..96 {
            let s = s.client();
            let cancel = stop.clone();
            tasks.spawn(async move {
                while !cancel.is_cancelled() {
                    s.status().await.unwrap();
                    s.page(ion_agent::Seq(0), 8).await.unwrap();
                }
            });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            if interrupt {
                s.interrupt().await.unwrap();
                assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
                drop(tx);
            } else {
                tx.send(()).unwrap();
                assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Completed);
            }
        })
        .await
        .unwrap();
        stop.cancel();
        while let Some(out) = tasks.join_next().await {
            out.unwrap();
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn system_and_schema_envelope_reduce_the_tool_view_allowance() {
    use std::sync::Arc;

    use ion_agent::{
        ContextConfig, Entry, Runtime, ScriptedProvider, Seq, ToolContext, ToolOutput, ToolSpec,
        fn_tool,
    };
    use serde_json::{Value, json};

    use super::{call, calls, model, say};

    for system in [false, true] {
        let tool = fn_tool(
            ToolSpec {
                name: "probe".into(),
                description: if system {
                    String::new()
                } else {
                    "d".repeat(2048)
                },
                schema: json!({"type":"object"}),
            },
            |args: Value, ctx: ToolContext| async move {
                assert_eq!(ctx.byte_budget, 0);
                Ok(ToolOutput {
                    model_view: args["text"].as_str().unwrap_or_default().into(),
                    truncated: args["clipped"] == true,
                    ..ToolOutput::default()
                })
            },
        );
        let script = Arc::new(ScriptedProvider::new([
            calls(vec![
                call("a", "probe", json!({"text":"output"})),
                call("b", "probe", json!({"clipped":true})),
                call("c", "probe", json!({})),
            ]),
            say("done"),
        ]));
        let rt = Runtime::builder(script.clone(), model())
            .context(ContextConfig {
                max_input_bytes: 1024,
                reply_reserve_bytes: 128,
                keep_recent_turns: 1,
            })
            .system(if system {
                vec!["s".repeat(2048)]
            } else {
                Vec::new()
            })
            .tools(vec![Arc::new(tool)])
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        assert_eq!(s.prompt("run").await.unwrap().text, "done");
        let records = s.page(Seq(0), 32).await.unwrap();
        let views: Vec<_> = records
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::ToolResult { model_view, .. } => Some(model_view.as_str()),
                _ => None,
            })
            .collect();
        let omitted = "[Tool output omitted: context budget exhausted.]";
        assert_eq!(views, [omitted, omitted, ""]);
        let requests = script.requests();
        let projected: Vec<_> = requests[1]
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|part| match part {
                ion_agent::ContentPart::ToolResult { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(projected, views);
        s.close().await.unwrap();
    }
}
