use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};
use ion_agent::*;
use tokio::sync::oneshot;

use serde_json::{Value, json};

use super::{call, calls, input, model, say};

fn done(s: &str) -> Result<EventStream, WireError> {
    Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(say(s)))])))
}

fn overflow() -> WireError {
    WireError::ContextOverflow("test window exceeded".into())
}

#[tokio::test]
async fn a_new_step_reopens_steering_after_the_previous_request_was_frozen() {
    #[derive(Default)]
    struct Gate {
        checking: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl Hook for Gate {
        fn pre_model<'a>(&'a self, req: &'a Request) -> HookFuture<'a> {
            Box::pin(async move {
                if req.messages.last() == Some(&input("during stream")) {
                    self.checking.notify_one();
                    self.release.notified().await;
                }
                Ok(())
            })
        }
    }
    let (entered, streaming) = oneshot::channel();
    let (finish, release) = oneshot::channel();
    let first: EventStream = Box::pin(stream::once(async move {
        entered.send(()).unwrap();
        release.await.unwrap();
        Ok(StreamEvent::Done(say("first")))
    }));
    let provider = Arc::new(ScriptedProvider::from_streams([Ok(first), done("second")]));
    let gate = Arc::new(Gate::default());
    let s = Runtime::builder(provider.clone(), model())
        .hooks(HookPipeline::new(vec![gate.clone()]))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = s.submit(input("start")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        streaming.await.unwrap();
        s.set_effort(Some(ion_ai::Effort::High)).await.unwrap();
        s.steer(run.turn(), None, input("during stream"))
            .await
            .unwrap();
        finish.send(()).unwrap();
        gate.checking.notified().await;
        s.steer(run.turn(), None, input("during next check"))
            .await
            .unwrap();
        gate.release.notify_one();
        assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
    })
    .await
    .unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].effort, None);
    assert_eq!(requests[1].effort, Some(ion_ai::Effort::High));
    assert_eq!(requests[0].messages, [input("start")]);
    assert!(
        requests[1]
            .messages
            .ends_with(&[input("during stream"), input("during next check")])
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn bounded_preview_remains_a_prefix_across_unicode_deltas() {
    let prefix = "a".repeat(50 * 1024 - 1);
    let answer = format!("{prefix}🐈!");
    let (tx, rx) = oneshot::channel();
    let response = say(&answer);
    let events: EventStream = Box::pin(
        stream::iter([
            Ok(StreamEvent::TextDelta(prefix.clone())),
            Ok(StreamEvent::TextDelta("🐈".into())),
            Ok(StreamEvent::TextDelta("!".into())),
            Ok(StreamEvent::ReasoningDelta("still streaming".into())),
        ])
        .chain(stream::once(async move {
            rx.await.unwrap();
            Ok(StreamEvent::Done(response))
        })),
    );
    let rt = Runtime::builder(ScriptedProvider::from_streams([Ok(events)]), model())
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut obs = s.observe();
    let turn = s.submit(input("prompt")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(msg) = obs.recv().await {
            if let Notice::Live { tail, .. } = msg
                && !tail.reasoning.is_empty()
            {
                assert!(tail.text == prefix);
                return;
            }
        }
        panic!("missing live preview");
    })
    .await
    .unwrap();
    tx.send(()).unwrap();
    assert!(s.wait(turn).await.unwrap().text == answer);
    s.close().await.unwrap();
}

#[tokio::test]
async fn dropped_stream_retries_without_committing_or_repeating_live_text() {
    let (tx, rx) = oneshot::channel();
    let dropped: EventStream = Box::pin(
        stream::iter([Ok(StreamEvent::TextDelta("discarded".into()))]).chain(stream::once(async {
            rx.await.unwrap();
            Err(WireError::TruncatedStream("test drop".into()))
        })),
    );
    let saved: EventStream = Box::pin(
        stream::iter([Ok(StreamEvent::TextDelta(String::new()))])
            .chain(stream::once(async {
                tokio::time::sleep(Duration::from_millis(12)).await;
                Ok(StreamEvent::ReasoningDelta("thinking".into()))
            }))
            .chain(stream::once(async {
                tokio::time::sleep(Duration::from_millis(15)).await;
                Ok(StreamEvent::Done(say("saved")))
            })),
    );
    let script = Arc::new(ScriptedProvider::from_streams([Ok(dropped), Ok(saved)]));
    let rt = Runtime::builder(script.clone(), model())
        .retry(RetryPolicy {
            initial_delay: Duration::ZERO,
            ..RetryPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut observer = s.observe();
    let turn = s.submit(input("prompt")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(2), async {
        let snapshot = loop {
            if let Some(Notice::Live { tail, .. }) = observer.recv().await {
                break tail;
            }
        };
        assert_eq!(snapshot.text, "discarded");
        assert_eq!(snapshot, s.status_detail().await.unwrap().live);
        // A transport retry is still the original request, not a new step.
        s.set_effort(Some(Effort::High)).await.unwrap();
        tx.send(()).unwrap();
        assert!(matches!(
            observer.recv().await,
            Some(Notice::Live { tail, .. }) if tail.text.is_empty() && tail.reasoning.is_empty() && tail.retry.is_some_and(|r| r.number == 1 && r.reason == ion_ai::RetryReason::TruncatedStream && r.delay.is_zero())
        ));
        assert_eq!(snapshot.text, "discarded");
    })
    .await
    .unwrap();
    assert_eq!(s.wait(turn).await.unwrap().text, "saved");
    let mut measured = false;
    while let Some(note) = observer.recv().await {
        match note {
            Notice::StreamTiming {
                turn: id,
                first,
                generation,
            } => {
                assert_eq!(turn, id);
                assert!(!measured);
                assert!(first >= Duration::from_millis(12));
                assert!(generation >= Duration::from_millis(15));
                measured = true;
            }
            Notice::Committed(r) if matches!(r.entry, Entry::AssistantCommitted { .. }) => {
                assert!(measured);
                break;
            }
            Notice::TurnSettled { .. } => panic!("missing response"),
            _ => {}
        }
    }
    assert_eq!(*s.status_detail().await.unwrap().live, LiveTail::default());
    let req = script.requests();
    assert_eq!(req.len(), 2);
    assert!(Arc::ptr_eq(&req[0], &req[1]));
    assert!(req.iter().all(|req| req.effort.is_none()));
    assert_eq!(s.settings().await.unwrap().effort, Some(Effort::High));
    assert!(
        req.iter()
            .all(|req| req.session_id.as_ref() == Some(&s.id().0))
    );
    let records = s.page(Seq(0), 32).await.unwrap();
    assert!(
        !serde_json::to_string(&records)
            .unwrap()
            .contains("discarded")
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::AssistantCommitted { .. }))
            .count(),
        1
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_preempts_a_continuously_ready_stream() {
    let (started, ready) = oneshot::channel();
    let (drained, mut end) = oneshot::channel();
    // Bounded so a regression fails instead of hanging the single-thread executor.
    let events: EventStream = Box::pin(
        stream::once(async move {
            started.send(()).unwrap();
            Ok(StreamEvent::TextDelta("partial".into()))
        })
        .chain(stream::iter(
            (0..100_000).map(|_| Ok(StreamEvent::TextDelta("x".into()))),
        ))
        .chain(stream::once(async move {
            drained.send(()).unwrap();
            std::future::pending().await
        })),
    );
    let script = Arc::new(ScriptedProvider::from_streams([Ok(events)]));
    let s = Runtime::builder(script.clone(), model())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let turn = s.submit(input("prompt")).await.unwrap().turn();
    ready.await.unwrap();
    s.interrupt().await.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    assert_eq!(end.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    assert_eq!(script.requests().len(), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_cancels_retry_after_sleep() {
    let script = Arc::new(ScriptedProvider::from_streams([
        Err(WireError::RateLimit {
            retry_after_ms: Some(60_000),
            msg: "slow down".into(),
        }),
        done("unexpected"),
    ]));
    let s = Runtime::builder(script.clone(), model())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let mut observer = s.observe();
    let turn = s.submit(input("prompt")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(observer.recv().await, Some(Notice::Live { tail, .. }) if tail.retry.is_some_and(|r| r.number == 1 && r.limit == 3 && r.reason == ion_ai::RetryReason::ProviderBackoff && r.delay == Duration::from_secs(60))) {}
        s.interrupt().await.unwrap();
    }).await.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    assert_eq!(script.requests().len(), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn http_provider_uses_only_the_runtime_retry_budget() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ion_ai::http::HttpClient;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ep = Endpoint {
        wire: WireFormat::Responses,
        base_url: format!("http://{}", sock.local_addr().unwrap())
            .parse()
            .unwrap(),
        api_key: None,
        headers: vec![],
        chat_token_field: None,
        chat_reasoning: None,
    };
    let count = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn({
        let count = count.clone();
        async move {
            loop {
                let (conn, _) = sock.accept().await.unwrap();
                let mut rx = BufReader::new(conn);
                let mut line = String::new();
                let mut n = 0;
                loop {
                    line.clear();
                    assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(s) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        n = s.trim().parse().unwrap();
                    }
                }
                rx.read_exact(&mut vec![0; n]).await.unwrap();
                count.fetch_add(1, Ordering::Relaxed);
                rx.get_mut().write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After-Ms: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            }
        }
    });
    for provider in [
        HttpProvider::new(ep.clone()).unwrap(),
        HttpProvider::from_client(HttpClient::new(ep).unwrap()),
    ] {
        let rt = Runtime::builder(provider, model()).build().unwrap();
        let s = rt.open_memory().await.unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), s.prompt("prompt"))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(out.outcome, TurnOutcome::Failed(msg) if msg.contains("HTTP 429")));
        assert_eq!(
            count.swap(0, Ordering::Relaxed),
            1 + usize::from(rt.profile().retry.max_retries)
        );
        s.close().await.unwrap();
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn retry_limits_and_permanent_errors_are_respected() {
    for (err, n) in [
        (WireError::Auth("denied".into()), 1),
        (WireError::Codec("bad".into()), 1),
        (WireError::PreviousResponseNotFound("missing".into()), 1),
        (
            WireError::RateLimit {
                retry_after_ms: Some(60_001),
                msg: "too long".into(),
            },
            1,
        ),
        (WireError::RequestTimeout("headers timed out".into()), 1),
        (WireError::ConnectionRefused("localhost".into()), 4),
        (WireError::Transport("down".into()), 4),
    ] {
        let script = Arc::new(ScriptedProvider::from_streams(
            (0..5).map(|_| Err(err.clone())),
        ));
        let rt = Runtime::builder(script.clone(), model())
            .retry(RetryPolicy {
                initial_delay: Duration::ZERO,
                ..RetryPolicy::default()
            })
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        let expected = match err {
            WireError::RateLimit { .. } => "rate limited (retry after 61s): too long".into(),
            _ => err.to_string(),
        };
        assert_eq!(
            s.prompt("prompt").await.unwrap().outcome,
            TurnOutcome::Failed(expected)
        );
        assert_eq!(script.requests().len(), n);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn logged_out_summarizer_allows_automatic_local_cuts_but_reports_manual_error() {
    struct LoggedOut;
    impl ModelProvider for LoggedOut {
        fn available(&self) -> bool {
            false
        }
        fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
            panic!("logged-out summarizer must not be dispatched")
        }
    }
    for threshold in [true, false] {
        let mut first = say(&"old log ".repeat(2000));
        first.usage = None;
        let mut responses = vec![Ok(
            Box::pin(stream::iter([Ok(StreamEvent::Done(first))])) as EventStream
        )];
        if !threshold {
            responses.push(Err(overflow()));
        }
        responses.push(done("done"));
        let task = Arc::new(ScriptedProvider::from_streams(responses));
        let rt = Runtime::builder(task.clone(), model())
            .compaction(CompactionPolicy {
                context_window: threshold.then_some(4096),
                keep_recent_tokens: 0,
                summarizer: Some(ResolvedModel::new(Arc::new(LoggedOut), model())),
                ..Default::default()
            })
            .build()
            .unwrap();
        let s = rt.open_memory().await.unwrap();
        s.prompt("build").await.unwrap();
        assert!(
            matches!(s.compact(None).await, Err(RuntimeError::Wire(WireError::Auth(msg))) if msg == "Compaction model unavailable; run /login")
        );
        assert_eq!(s.prompt("fix").await.unwrap().text, "done");
        let requests = task.requests();
        assert_eq!(requests.len(), if threshold { 2 } else { 3 });
        assert_eq!(
            requests.last().unwrap().messages.last(),
            Some(&input("fix"))
        );
        assert!(s.page(Seq(0), 64).await.unwrap().iter().any(|r| matches!(
            r.entry,
            Entry::Compaction {
                local_fallback: true,
                ..
            }
        )));
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn failed_overflow_summary_does_not_disappear_when_fallback_cannot_fit() {
    check_failed_summary("", "protocol error: summarizer returned no text").await;
    check_failed_summary(
        "valid summary",
        "context overflow: Compacted context does not fit the input budget",
    )
    .await;
}

async fn check_failed_summary(text: &str, expected: &str) {
    let task = Arc::new(ScriptedProvider::from_streams([
        done("initial"),
        Err(overflow()),
    ]));
    let summaries = Arc::new(ScriptedProvider::new([say(text)]));
    let rt = Runtime::builder(task.clone(), model())
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..Default::default()
        })
        .context(ContextConfig {
            max_input_bytes: 65,
            reply_reserve_bytes: 64,
            keep_recent_turns: 0,
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("original").await.unwrap();
    let mut obs = s.observe();
    assert_eq!(
        s.prompt("next").await.unwrap().outcome,
        TurnOutcome::Failed(overflow().to_string())
    );
    assert_eq!(summaries.requests().len(), 1);
    assert!(!s.status_detail().await.unwrap().compacting);
    assert!(
        !s.page(Seq(0), 40)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(r.entry, Entry::Compaction { .. }))
    );
    s.close().await.unwrap();
    let mut failures = Vec::new();
    while let Some(note) = obs.recv().await {
        if let Notice::CompactionFailed(message) = note {
            failures.push(message);
        }
    }
    assert_eq!(failures, [expected]);
}

#[tokio::test]
async fn overflow_does_not_install_an_oversized_summary_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.db");
    let task = Arc::new(ScriptedProvider::from_streams([
        done("initial"),
        Err(overflow()),
        done("retried"),
        done("after reopen"),
    ]));
    let too_big = "inflated summary".repeat(200);
    let rt = Runtime::builder(task.clone(), model())
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(
                Arc::new(ScriptedProvider::new([say(&too_big)])),
                model(),
            )),
            ..Default::default()
        })
        .context(ContextConfig {
            max_input_bytes: 1200,
            reply_reserve_bytes: 100,
            keep_recent_turns: 1,
        })
        .build()
        .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    s.prompt(format!("Original goal. {}", "x".repeat(650)))
        .await
        .unwrap();
    assert_eq!(s.prompt("current request").await.unwrap().text, "retried");
    let records = s.page(Seq(0), 40).await.unwrap();
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::Compaction { summary, .. } if summary.starts_with("Earlier turns:") && summary.contains("[instruction omitted]") && !summary.contains("Original goal."))));
    let reqs = task.requests();
    assert!(
        serde_json::to_vec(&reqs[2]).unwrap().len() < serde_json::to_vec(&reqs[1]).unwrap().len()
    );
    let summary = &reqs[2].messages[0];
    assert_eq!(summary.role, Role::User);
    assert!(!reqs[2].system.iter().any(|s| s.contains("Original goal.")));
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    assert_eq!(task.requests().len(), 3);
    s.prompt("next").await.unwrap();
    assert_eq!(&task.requests()[3].messages[0], summary);
    s.close().await.unwrap();
}

#[tokio::test]
async fn task_retries_the_same_attempt_once_without_replaying_a_tool() {
    let response = calls(vec![call("once", "echo", json!({}))]);
    let script = Arc::new(ScriptedProvider::from_events([
        vec![Ok(StreamEvent::Done(say("first")))],
        vec![Ok(StreamEvent::Done(response))],
        vec![Err(overflow())],
        vec![Ok(StreamEvent::Done(say("recovered")))],
    ]));
    let summaries = Arc::new(ScriptedProvider::new([say("summary")]));
    let tool = fn_tool(
        ToolSpec {
            name: "echo".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        |_: Value, _| async {
            Ok(ToolOutput {
                model_view: "observed".into(),
                ..Default::default()
            })
        },
    );
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("settled").await.unwrap();
    let end = s.prompt("tool").await.unwrap();
    assert_eq!(end.text, "recovered");
    let rows = s.page(Seq(0), 64).await.unwrap();
    assert!(rows.iter().any(|row| matches!(row.entry,
        Entry::AssistantCommitted { turn, attempt, stop: StopReason::EndTurn, .. }
            if turn == end.turn && attempt.0 == 2
    )));
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row.entry, Entry::ToolResult { .. }))
            .count(),
        1
    );
    assert!(
        rows.iter()
            .any(|row| matches!(row.entry, Entry::Compaction { .. }))
    );
    assert_eq!(summaries.requests().len(), 1);
    let requests = script.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[3]
            .messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .any(|part| matches!(part,ContentPart::ToolResult {call_id,..} if call_id=="once"))
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn overflow_retries_once_and_resets_for_the_next_turn() {
    let script = Arc::new(ScriptedProvider::from_streams([
        done("first"),
        Err(overflow()),
        Err(overflow()),
        Err(overflow()),
        done("recovered"),
    ]));
    let summaries = Arc::new(ScriptedProvider::new([
        say("summary one"),
        say("summary two"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("settled").await.unwrap();
    assert_eq!(
        s.prompt("overflows twice").await.unwrap().outcome,
        TurnOutcome::Failed(overflow().to_string())
    );
    assert_eq!(s.prompt("overflows once").await.unwrap().text, "recovered");

    assert_eq!(summaries.requests().len(), 2);
    let req = script.requests();
    assert_eq!(req.len(), 5);
    assert_eq!(req[2].messages.last(), Some(&input("overflows twice")));
    let records = s.page(Seq(0), 64).await.unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::Compaction { .. }))
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::ModelAborted { .. }))
            .count(),
        1
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn silent_overflow_with_prompt_only_requires_a_settled_cut() {
    for (prior, enabled, recovered) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let mut resp = say("invalid");
        resp.stop = StopReason::MaxTokens;
        resp.usage = Some(Usage {
            input: 100_000,
            ..Usage::default()
        });
        let mut script = Vec::new();
        if prior {
            script.push(say("first"));
        }
        script.push(resp);
        script.push(say("recovered"));
        let script = Arc::new(ScriptedProvider::new(script));
        let summaries = Arc::new(ScriptedProvider::new([say("summary")]));
        let s = Runtime::builder(script.clone(), model())
            .compaction(CompactionPolicy {
                enabled,
                context_window: Some(100_000),
                summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
                ..CompactionPolicy::default()
            })
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        if prior {
            s.prompt("settled").await.unwrap();
        }
        let out = s.prompt("active").await.unwrap();
        assert_eq!(out.outcome == TurnOutcome::Completed, recovered);
        assert_eq!(out.text, if recovered { "recovered" } else { "" });
        assert_eq!(summaries.requests().len(), usize::from(recovered));
        assert_eq!(
            script.requests().len(),
            1 + usize::from(prior) + usize::from(recovered)
        );
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn overflow_prune_cannot_spend_the_savings_on_a_command_reminder() {
    async fn run(max_input_bytes: usize) -> Vec<Arc<Request>> {
        let invoke = |name| {
            let response = calls(vec![call(name, name, json!({}))]);
            Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(response))])) as EventStream)
        };
        let script = Arc::new(ScriptedProvider::from_streams([
            invoke("bash"),
            invoke("launch"),
            Err(overflow()),
            done("recovered"),
        ]));
        let spec = |name: &str| ToolSpec {
            name: name.into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        };
        let bash = fn_tool(spec("bash"), |_: Value, _| async {
            Ok(ToolOutput {
                model_view: "x".repeat(260),
                ..ToolOutput::default()
            })
        })
        .with_command_controls();
        let launch = fn_tool(spec("launch"), |_: Value, ctx| async move {
            ctx.start_command(Duration::ZERO, |io| async move {
                let stop = io.stop.clone();
                let _pipes = io.started();
                stop.cancelled().await;
                Ok(ToolOutput::default())
            })
            .await
        });
        let session = Runtime::builder(script.clone(), model())
            .tools(vec![Arc::new(bash), Arc::new(launch)])
            .context(ContextConfig {
                max_input_bytes,
                reply_reserve_bytes: 0,
                keep_recent_turns: 0,
            })
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        assert_eq!(session.prompt("start").await.unwrap().text, "recovered");
        assert_eq!(session.close().await.unwrap().commands.len(), 1);
        script.requests()
    }

    // Calibrate against the actual envelope and reminder, not a fixed wire size.
    let roomy = run(100_000).await;
    let reminder = roomy[2].messages.last().unwrap().text();
    assert!(reminder.contains("Uncollected bash") && reminder.contains("via tool"));
    let tight = run(ion_ai::json_len(&*roomy[2]).unwrap() - 16).await;
    assert_eq!(tight.len(), 4);
    assert_eq!(tight[2].messages.last().unwrap().role, Role::Tool);
    let rejected = ion_ai::json_len(&*tight[2]).unwrap();
    let retry = ion_ai::json_len(&*tight[3]).unwrap();
    assert!(retry < rejected, "retry {retry} >= rejected {rejected}");
}

#[tokio::test]
async fn chat_reasoning_allows_overflow_recovery_without_repeating_tools() {
    use ion_ai::{ReplayScope, SseEvent, codec::chat::ChatDecoder};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Chat(ScriptedProvider);
    impl ModelProvider for Chat {
        fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
            self.0.stream(req)
        }
        fn wire_format(&self) -> Option<WireFormat> {
            Some(WireFormat::ChatCompletions)
        }
        fn replay_scope(&self) -> Option<ReplayScope> {
            Some(ReplayScope::new("chat", None))
        }
    }
    let round = |id: &str| {
        let mut dec = ChatDecoder::for_model(model().provider, &model().model.0);
        dec.feed(&SseEvent {
            event: None,
            data: json!({"choices":[{"delta":{"reasoning_content":"plan", "tool_calls":[
                {"index":0,"id":id,"function":{"name":"large","arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}]})
            .to_string(),
        })
        .unwrap();
        vec![Ok(StreamEvent::Done(dec.finish().unwrap()))]
    };
    let provider = Arc::new(Chat(ScriptedProvider::from_events([
        round("a"),
        round("b"),
        round("c"),
        vec![Err(overflow())],
        vec![Ok(StreamEvent::Done(say("recovered")))],
    ])));
    let count = Arc::new(AtomicUsize::new(0));
    let executed = count.clone();
    let large = fn_tool(
        ToolSpec {
            name: "large".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        move |_: Value, _| {
            executed.fetch_add(1, Ordering::SeqCst);
            async {
                Ok(ToolOutput {
                    model_view: "x".repeat(20_000),
                    ..Default::default()
                })
            }
        },
    );
    let s = Runtime::builder(provider.clone(), model())
        .tools(vec![Arc::new(large)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let result = s.prompt("three rounds").await.unwrap();
    assert_eq!(result.outcome, TurnOutcome::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let requests = provider.0.requests();
    assert_eq!(requests.len(), 5);
    let before = &requests[3].messages;
    let retry = &requests[4].messages;
    assert_eq!(before.len(), 7);
    assert!(retry.ends_with(&before[5..]));
    assert!(matches!(&before[5].parts[0], ContentPart::Reasoning { text, .. } if text == "plan"));
    assert!(
        matches!(&before[6].parts[0], ContentPart::ToolResult {call_id, text, ..} if call_id == "c" && text.len() == 20_000)
    );
    assert!(ion_ai::json_len(retry).unwrap() < ion_ai::json_len(before).unwrap() / 2);
    s.close().await.unwrap();
}

#[tokio::test]
async fn overflow_prunes_a_single_turn_and_retries_only_once() {
    for recover in [true, false] {
        let batch = |ids: &[&str]| {
            Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(calls(
                ids.iter()
                    .map(|id| call(id, "large", json!({"id": id})))
                    .collect(),
            )))])) as EventStream)
        };
        let script = Arc::new(ScriptedProvider::from_streams([
            batch(&["a", "b"]),
            batch(&["c", "d"]),
            Err(overflow()),
            if recover {
                batch(&["e"])
            } else {
                Err(overflow())
            },
            done("recovered"),
        ]));
        let tool = fn_tool(
            ToolSpec {
                name: "large".into(),
                description: String::new(),
                schema: json!({"type":"object"}),
            },
            |args: Value, _| async move {
                let text = args["id"].as_str().unwrap().repeat(20_000);
                Ok(ToolOutput {
                    raw: Some(text.as_bytes().to_vec()),
                    model_view: text,
                    ..ToolOutput::default()
                })
            },
        );
        let s = Runtime::builder(script.clone(), model())
            .tools(vec![Arc::new(tool)])
            .build()
            .unwrap()
            .open_memory()
            .await
            .unwrap();
        let result = s.prompt("single turn").await.unwrap();
        if recover {
            assert_eq!(result.outcome, TurnOutcome::Completed);
            assert_eq!(result.text, "recovered");
        } else {
            assert_eq!(result.outcome, TurnOutcome::Failed(overflow().to_string()));
        }
        let requests = script.requests();
        assert_eq!(requests.len(), 4 + usize::from(recover));
        let orig = &requests[2].messages;
        let retry = &requests[3].messages;
        assert_eq!(retry.len(), 7);
        assert_eq!(retry[0], input("single turn"));
        if recover {
            let continued = &requests[4].messages;
            assert_eq!(&continued[..7], retry);
            assert!(
                matches!(&continued[8].parts[..], [ContentPart::ToolResult { call_id, text, .. }]
                if call_id == "e" && text.len() == 20_000)
            );
        }
        for (i, ids) in [(1, ["a", "b"]), (4, ["c", "d"])] {
            assert_eq!(retry[i], orig[i]);
            for (j, id) in ids.into_iter().enumerate() {
                let n = i + j + 1;
                let [
                    ContentPart::ToolResult {
                        call_id,
                        name,
                        text,
                        ..
                    },
                ] = &retry[n].parts[..]
                else {
                    panic!("expected tool result");
                };
                assert_eq!((call_id.as_str(), name.as_str()), (id, "large"));
                if i == 1 {
                    assert!(text.starts_with("[Artifact ") && text.len() < 300);
                    assert!(text.ends_with(&id.repeat(160)));
                } else {
                    assert_eq!(retry[n], orig[n]);
                }
            }
        }
        let records = s.page(Seq(0), 64).await.unwrap();
        assert!(
            !records
                .iter()
                .any(|rec| matches!(rec.entry, Entry::Compaction { .. }))
        );
        let views: Vec<_> = records
            .iter()
            .filter_map(|rec| match &rec.entry {
                Entry::ToolResult {
                    model_view,
                    artifact: Some(span),
                    ..
                } => Some((model_view.len(), span.bytes)),
                _ => None,
            })
            .collect();
        assert_eq!(views, vec![(20_000, 20_000); 4 + usize::from(recover)]);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn overflow_prunes_active_tools_only_when_settled_compaction_is_insufficient() {
    for (remote, needs_split) in [(true, true), (false, true), (true, false), (false, false)] {
        let limit = if needs_split { 48 } else { 128 } * 1024;
        let batch = |id| {
            let args = if id == "b" {
                json!({"content": "x".repeat(36_000)})
            } else {
                json!({})
            };
            let response = calls(vec![call(id, "large", args)]);
            Ok(Box::pin(stream::iter([Ok(StreamEvent::Done(response))])) as EventStream)
        };
        let script = Arc::new(ScriptedProvider::from_streams([
            done("ok"),
            batch("a"),
            batch("b"),
            Err(overflow()),
            done("recovered"),
            done("after reopen"),
        ]));
        let summaries = Arc::new(ScriptedProvider::from_streams([if remote {
            done("small summary")
        } else {
            Err(WireError::InvalidRequest("summarizer refused".into()))
        }]));
        let tool = fn_tool(
            ToolSpec {
                name: "large".into(),
                description: String::new(),
                schema: json!({"type":"object"}),
            },
            |args: Value, _| async move {
                Ok(ToolOutput {
                    model_view: if args.get("content").is_some() {
                        "written".into()
                    } else {
                        "a".repeat(18_000)
                    },
                    ..ToolOutput::default()
                })
            },
        );
        let rt = Runtime::builder(script.clone(), model())
            .tools(vec![Arc::new(tool)])
            .context(ContextConfig {
                max_input_bytes: limit,
                reply_reserve_bytes: 0,
                keep_recent_turns: 1,
            })
            .compaction(CompactionPolicy {
                summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
                ..CompactionPolicy::default()
            })
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let s = rt.open_or_create(&path).await.unwrap();
        // Neither the active split nor the settled checkpoint alone fits 48 KiB.
        let prior = "old ".repeat(4500);
        assert_eq!(s.prompt(prior).await.unwrap().text, "ok");
        assert_eq!(
            s.prompt("large active loop").await.unwrap().text,
            "recovered"
        );
        assert_eq!(summaries.requests().len(), 1);
        let rows = s.page(Seq(0), 64).await.unwrap();
        let checkpoint = rows.iter().position(|r| {
            matches!(r.entry, Entry::Compaction { local_fallback, .. } if local_fallback != remote)
        }).expect("missing settled checkpoint");
        if needs_split {
            assert!(matches!(
                rows[checkpoint + 1].entry,
                Entry::ContextPruned { .. }
            ));
        }
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r.entry, Entry::ToolResult { .. }))
                .count(),
            2
        );
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r.entry, Entry::ContextPruned { .. }))
                .count(),
            usize::from(needs_split)
        );
        let reqs = script.requests();
        assert_eq!(reqs.len(), 5);
        let tool_view = |req: &Request, id: &str| {
            req.messages
                .iter()
                .flat_map(|msg| &msg.parts)
                .find_map(|part| match part {
                    ContentPart::ToolResult { call_id, text, .. } if call_id == id => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        assert!(serde_json::to_vec(&reqs[4]).unwrap().len() < limit);
        assert_eq!(tool_view(&reqs[3], "a").len(), 18_000);
        if needs_split {
            assert!(tool_view(&reqs[4], "a").starts_with("[Tool output omitted]"));
        } else {
            assert_eq!(tool_view(&reqs[3], "a"), tool_view(&reqs[4], "a"));
        }
        assert_eq!(tool_view(&reqs[3], "b"), tool_view(&reqs[4], "b"));
        s.close().await.unwrap();
        let s = rt.open_existing(&path).await.unwrap();
        assert_eq!(s.prompt("continue").await.unwrap().text, "after reopen");
        assert!(script.requests()[5].messages.starts_with(&reqs[4].messages));
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn overflow_retry_keeps_later_steering_out_of_the_frozen_attempt() {
    let (tx, rx) = oneshot::channel();
    let dropped: EventStream = Box::pin(
        stream::iter([Ok(StreamEvent::TextDelta("in flight".into()))]).chain(stream::once(async {
            rx.await.unwrap();
            Err(overflow())
        })),
    );
    let (started, ready) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let summary: EventStream = Box::pin(stream::once(async {
        started.send(()).unwrap();
        gate.await.unwrap();
        Ok(StreamEvent::Done(say("summary")))
    }));
    let script = Arc::new(ScriptedProvider::from_streams([
        done("prior"),
        Ok(dropped),
        done("retry"),
        done("steered"),
        done("reopened"),
    ]));
    let summaries = Arc::new(ScriptedProvider::from_streams([
        Err(WireError::Transport("summary stream dropped".into())),
        Ok(summary),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .retry(RetryPolicy {
            initial_delay: Duration::ZERO,
            ..RetryPolicy::default()
        })
        .compaction(CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(summaries.clone(), model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retry.db");
    let s = rt.open_new(&path).await.unwrap();
    s.prompt("prior task").await.unwrap();
    let mut observer = s.observe();
    let turn = s.submit(input("new task")).await.unwrap().turn();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(observer.recv().await, Some(Notice::Live { tail, .. }) if tail.text == "in flight")
        {
        }
        s.steer(turn, None, input("late steering")).await.unwrap();
        tx.send(()).unwrap();
        ready.await.unwrap();
        s.steer(turn, None, input("during summary")).await.unwrap();
        release.send(()).unwrap();
        s.wait(turn).await.unwrap()
    })
    .await
    .unwrap();
    let req = script.requests();
    assert_eq!(req.len(), 4);
    let assistant = |text| Message {
        role: Role::Assistant,
        parts: say(text).parts,
    };
    let mut expected = req[2].messages.clone();
    assert_eq!(expected.len(), 2);
    assert!(matches!(&expected[0].parts[..], [ContentPart::Text(s)] if s.contains("summary")));
    assert_eq!(expected[1], input("new task"));
    expected.extend([
        assistant("retry"),
        input("late steering"),
        input("during summary"),
    ]);
    assert_eq!(req[3].messages, expected);
    let req = summaries.requests();
    assert_eq!(req.len(), 2);
    assert_eq!(req[0], req[1]);
    let [ContentPart::Text(body)] = &req[0].messages[0].parts[..] else {
        panic!("expected a summary request");
    };
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body["settled_transcript"],
        json!([input("prior task"), assistant("prior")])
    );
    s.close().await.unwrap();
    let s = rt.open_existing(&path).await.unwrap();
    s.prompt("next").await.unwrap();
    expected.extend([assistant("steered"), input("next")]);
    assert_eq!(script.requests()[4].messages, expected);
    s.close().await.unwrap();
}

fn summarizing(summary: EventStream) -> (Runtime, Arc<ScriptedProvider>) {
    let summaries = Arc::new(ScriptedProvider::from_streams([Ok(summary)]));
    let mut prior = say("first");
    prior.usage = Some(Usage {
        input: 90_000,
        ..Usage::default()
    });
    let script = Arc::new(ScriptedProvider::new([
        prior,
        say("original"),
        say("steered"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 32_000,
            reply_reserve_bytes: 100,
            keep_recent_turns: 0,
        })
        .compaction(CompactionPolicy {
            context_window: Some(100_000),
            summarizer: Some(ion_agent::ResolvedModel::new(summaries, model())),
            ..CompactionPolicy::default()
        })
        .build()
        .unwrap();
    (rt, script)
}

#[tokio::test]
async fn steering_during_compaction_stays_on_the_active_turn() {
    let (started, ready) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let summary: EventStream = Box::pin(stream::once(async {
        started.send(()).unwrap();
        gate.await.unwrap();
        Ok(StreamEvent::Done(say("summary")))
    }));
    let (rt, script) = summarizing(summary);
    let s = rt.open_memory().await.unwrap();
    s.prompt("prior task").await.unwrap();
    let turn = s.submit(input("active")).await.unwrap().turn();
    // The steer arrives after the compaction cut was chosen.
    let steer = input(&"change direction".repeat(2_000));
    let key = RequestKey("during-summary".into());
    let end = tokio::time::timeout(Duration::from_secs(2), async {
        ready.await.unwrap();
        assert_eq!(
            s.steer(turn, Some(key.clone()), steer.clone())
                .await
                .unwrap(),
            Admission::Steered(turn)
        );
        assert!(matches!(
            s.steer(turn, Some(key), steer.clone()).await.unwrap(),
            Admission::Existing {
                status: ReceiptStatus::Active,
                ..
            }
        ));
        release.send(()).unwrap();
        s.wait_task(turn).await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(end.turn, turn);
    assert_eq!(end.outcome, TurnOutcome::Completed);
    let req = script.requests();
    assert_eq!(req.len(), 2);
    assert!(
        matches!(&req[1].messages[0].parts[..], [ContentPart::Text(s)] if s.contains("summary"))
    );
    assert!(req[1].messages.contains(&input("active")));
    assert_eq!(req[1].messages.last(), Some(&steer));
    assert_eq!(req[1].messages.iter().filter(|m| **m == steer).count(), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn interrupt_aborts_automatic_summarization_without_committing_a_cut() {
    let (tx, rx) = oneshot::channel();
    let summary: EventStream = Box::pin(stream::once(async {
        tx.send(()).unwrap();
        std::future::pending().await
    }));
    let (rt, script) = summarizing(summary);
    let s = rt.open_memory().await.unwrap();
    s.prompt("first task").await.unwrap();
    let run = s.submit(input("next task")).await.unwrap();
    let turn = run.turn();
    tokio::time::timeout(Duration::from_secs(2), async {
        rx.await.unwrap();
        s.interrupt().await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    assert_eq!(script.requests().len(), 1);
    assert!(
        !s.page(Seq(0), 64)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(r.entry, Entry::Compaction { .. }))
    );
    s.close().await.unwrap();
}
