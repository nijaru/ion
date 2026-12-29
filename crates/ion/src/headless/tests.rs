#![allow(clippy::unwrap_used)]

use std::{
    fs,
    path::PathBuf,
    pin::Pin,
    task::{Context, Poll},
};

use ion_agent::{Runtime, ScriptedProvider};
use ion_ai::{Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason};
use ion_session::{SqliteHistory, SqliteJournal, ToolStatus};
use serde_json::{Value, json};

use super::*;

struct Capture {
    buf: Vec<u8>,
    db: PathBuf,
    available_at_flush: bool,
}

impl AsyncWrite for Capture {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.buf.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.available_at_flush = SqliteJournal::open_existing(&self.db).is_ok();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn scripted_turn_runs_coding_tool_and_releases_writer_before_final_flush() {
    let dir = tempfile::tempdir().unwrap();
    for json in [false, true] {
        let name = if json { "json" } else { "text" };
        let db = dir.path().join(format!("{name}.db"));
        let script = ScriptedProvider::new([
            Response {
                parts: vec![
                    ContentPart::Text("Writing file".into()),
                    ContentPart::ToolCall {
                        id: "write_1".into(),
                        name: "write".into(),
                        args: json!({"path":name,"content":"fixture"}),
                        replay: None,
                    },
                ],
                stop: StopReason::ToolUse,
                usage: Some(Usage {
                    input: 7,
                    output: 3,
                    cache_read: 2,
                    cache_write: 1,
                }),
                response_id: None,
            },
            Response {
                parts: vec![ContentPart::Text("fixed".into())],
                stop: StopReason::EndTurn,
                usage: Some(Usage {
                    input: 10,
                    output: 5,
                    cache_read: 3,
                    cache_write: 4,
                }),
                response_id: None,
            },
        ]);
        let rt = Runtime::builder(
            script,
            ModelRef {
                provider: ProviderId("script".into()),
                model: ModelId("test".into()),
            },
        )
        .cwd(dir.path())
        .tools(ion_harness::tools())
        .build()
        .unwrap();
        let session = rt.open_or_create(&db).await.unwrap();
        let mut out = Capture {
            buf: Vec::new(),
            db: db.clone(),
            available_at_flush: false,
        };
        run_to(
            session,
            vec!["fix".into()],
            json,
            false,
            false,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        assert!(out.available_at_flush);
        assert_eq!(fs::read(dir.path().join(name)).unwrap(), b"fixture");
        let text = String::from_utf8(out.buf).unwrap();
        if json {
            let events: Vec<Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let done = events.last().unwrap();
            assert_eq!(done["outcome"], "Completed");
            assert_eq!(done["type"], "done");
            assert_eq!(done["event"], "turn_settled");
            assert_eq!(done["final_text"], "fixed");
            assert_eq!(
                done["usage"],
                json!({"input":17,"output":8,"cache_read":5,"cache_write":5})
            );
            assert!(
                events
                    .iter()
                    .any(|v| v["record"]["entry"]["kind"] == "tool_result")
            );
        } else {
            assert_eq!(text, "Writing file\nfixed\n");
        }
        let history = SqliteHistory::open(&db).unwrap();
        assert!(history.page(Seq(0), 8).unwrap().iter().any(|rec| matches!(
            rec.entry,
            Entry::ToolResult {
                status: ToolStatus::Ok,
                ..
            }
        )));
    }
}

#[tokio::test]
async fn interruption_finishes_a_partial_frame_after_releasing_the_writer() {
    use ion_agent::{ModelProvider, Request, StreamFuture};
    use tokio::{
        io::{AsyncReadExt, duplex},
        sync::oneshot,
        time::{sleep, timeout},
    };

    struct Waiting;
    impl ModelProvider for Waiting {
        fn stream(&self, _: std::sync::Arc<Request>) -> StreamFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("stopped.db");
    let session = Runtime::builder(
        Waiting,
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_or_create(&db)
    .await
    .unwrap();
    let id = session.id().clone();
    let (mut rx, tx) = duplex(8);
    let (cancel, stop) = oneshot::channel();
    let run = run_to(
        session,
        vec!["cancel this turn".into()],
        true,
        false,
        false,
        tx,
        async {
            stop.await.unwrap();
            Stop::Signal(143)
        },
    );
    let read = async {
        let first = rx.read_u8().await.unwrap();
        assert_eq!(first, b'{');
        cancel.send(()).unwrap();
        loop {
            if SqliteJournal::open_existing(&db).is_ok() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        let mut buf = vec![first];
        rx.read_to_end(&mut buf).await.unwrap();
        buf
    };
    let (res, buf) = timeout(Duration::from_secs(5), async { tokio::join!(run, read) })
        .await
        .unwrap();
    assert_eq!(res.unwrap(), 143);
    let text = String::from_utf8(buf).unwrap();
    let events: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "committed");
    assert_eq!(events.last().unwrap()["event"], "turn_settled");
    assert_eq!(events.last().unwrap()["outcome"], "Stopped");
    assert_eq!(events.last().unwrap()["session_id"], json!(id));
    let records = SqliteHistory::open(db).unwrap().page(Seq(0), 16).unwrap();
    let emitted: Vec<_> = events[..events.len() - 1]
        .iter()
        .filter_map(|event| event.get("record"))
        .collect();
    assert_eq!(json!(emitted), json!(records));
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnded {
            outcome: TurnOutcome::Stopped,
            ..
        }
    ));
}

#[tokio::test]
async fn interruption_resumes_partial_plain_output_including_later_parts() {
    let script = ScriptedProvider::new([Response {
        parts: vec![
            ContentPart::Text("first part".into()),
            ContentPart::Text(" and second".into()),
        ],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    }]);
    let session = Runtime::builder(
        script,
        ModelRef {
            provider: ProviderId("test".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let (mut rx, tx) = tokio::io::duplex(3);
    let (cancel, stop) = tokio::sync::oneshot::channel();
    let run = run_to(
        session,
        vec!["print".into()],
        false,
        false,
        false,
        tx,
        async {
            stop.await.unwrap();
            Stop::Signal(130)
        },
    );
    let read = async {
        let mut bytes = vec![rx.read_u8().await.unwrap()];
        cancel.send(()).unwrap();
        rx.read_to_end(&mut bytes).await.unwrap();
        bytes
    };
    let (result, bytes) = tokio::join!(run, read);
    assert_eq!(result.unwrap(), 130);
    assert_eq!(bytes, b"first part and second\n");
}

#[tokio::test]
async fn tty_output_strips_terminal_controls_and_pipes_and_json_preserve_them() {
    for (tty, json) in [(true, false), (false, false), (true, true)] {
        let text = "start\x1b]52;c;base64\x07\x1b[2Jend";
        let script = ScriptedProvider::new([Response {
            parts: vec![ContentPart::Text(text.into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }]);
        let rt = Runtime::builder(
            script,
            ModelRef {
                provider: ProviderId("test".into()),
                model: ModelId("test".into()),
            },
        )
        .build()
        .unwrap();
        let session = rt.open_memory().await.unwrap();
        let mut out = Vec::new();
        run_to(
            session,
            vec!["render".into()],
            json,
            tty,
            false,
            &mut out,
            std::future::pending(),
        )
        .await
        .unwrap();
        if json {
            let preserved = out
                .split(|b| *b == b'\n')
                .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                .any(|row| {
                    row["record"]["entry"]["msg"]["parts"]
                        .to_string()
                        .contains("base64")
                });
            assert!(preserved);
        } else if tty {
            assert_eq!(out, b"startend\n");
        } else {
            assert_eq!(out, format!("{text}\n").as_bytes());
        }
    }
}

#[tokio::test]
async fn recovery_settles_before_the_follow_up_is_admitted() {
    use ion_session::Event as Input;
    use ion_session::{Journal, TurnMachine, WallMs};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("passive.db");
    let say = |s: &str| Response {
        parts: vec![ContentPart::Text(s.into())],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    };
    let rt = Runtime::builder(
        ScriptedProvider::new([say("recovered"), say("follow-up")]),
        ModelRef {
            provider: ProviderId("script".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let mut db = SqliteJournal::open_new(&path, ion_session::SessionId("recovery".into())).unwrap();
    let start = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Input::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("original".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(start.into_plan().unwrap()).unwrap();
    drop(db);

    let session = rt.open_existing(&path).await.unwrap();
    let mut out = Vec::new();
    run_to(
        session,
        vec!["follow-up".into()],
        true,
        false,
        true,
        &mut out,
        std::future::pending(),
    )
    .await
    .unwrap();
    let rows: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let ended = rows
        .iter()
        .position(|row| row["event"] == "turn_settled" && row["turn"] == 1)
        .unwrap();
    let started = rows
        .iter()
        .position(|row| row["record"]["entry"]["kind"] == "turn_started")
        .unwrap();
    assert!(ended < started);
    assert_eq!(rows[ended]["outcome"], "Completed");
    assert_eq!(rows[ended]["final_text"], "recovered");
    assert_eq!(
        rows[started]["record"]["entry"]["input"]["parts"],
        json!([{"Text":"follow-up"}])
    );
    assert_eq!(
        rows.last().unwrap(),
        &json!({"event":"turn_settled","session_id":"recovery","type":"done","turn":2,"outcome":"Completed","final_text":"follow-up",
            "usage":{"input":0,"output":0,"cache_read":0,"cache_write":0}})
    );
}

#[tokio::test]
async fn multi_prompt_streams_in_order_and_stops_at_the_output_limit() {
    let say = |text: &str, stop| Response {
        parts: vec![ContentPart::Text(text.into())],
        stop,
        usage: None,
        response_id: None,
    };
    let provider = std::sync::Arc::new(ScriptedProvider::new([
        say("first reply", StopReason::EndTurn),
        say("truncated reply", StopReason::MaxTokens),
    ]));
    let rt = Runtime::builder(
        provider.clone(),
        ModelRef {
            provider: ProviderId("script".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let mut out = Vec::new();
    let err = run_to(
        rt.open_memory().await.unwrap(),
        ["first", "second", "never"].map(String::from).to_vec(),
        true,
        false,
        false,
        &mut out,
        std::future::pending(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "turn reached the output token limit");
    let done: Vec<_> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .filter(|row| row["type"] == "done")
        .map(|row| row["outcome"].clone())
        .collect();
    assert_eq!(done, ["Completed", "MaxTokens"]);
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].messages.last(),
        Some(&crate::message("first".into()))
    );
    assert_eq!(
        reqs[1].messages.last(),
        Some(&crate::message("second".into()))
    );
    assert!(
        reqs[1]
            .messages
            .iter()
            .any(|msg| msg.parts == [ContentPart::Text("first reply".into())])
    );
}

#[tokio::test]
async fn plain_output_prints_responses_text_parts() {
    let provider = std::sync::Arc::new(ScriptedProvider::new([Response {
        parts: vec![ContentPart::ResponsesText {
            text: "responses reply".into(),
            refusal: false,
            replay: None,
        }],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    }]));
    let rt = Runtime::builder(
        provider,
        ModelRef {
            provider: ProviderId("script".into()),
            model: ModelId("test".into()),
        },
    )
    .build()
    .unwrap();
    let mut out = Vec::new();
    run_to(
        rt.open_memory().await.unwrap(),
        vec!["hi".into()],
        false,
        false,
        false,
        &mut out,
        std::future::pending(),
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "responses reply\n");
}

async fn tool_session(fail_cleanup: bool) -> Session {
    use ion_agent::{ToolError, ToolOutput, ToolSpec, fn_tool};

    let tool = fn_tool(
        ToolSpec {
            name: "noop".into(),
            description: String::new(),
            schema: json!({"type":"object"}),
        },
        move |_: Value, _| async move {
            if fail_cleanup {
                return Err(ToolError::Cleanup("fixture cleanup".into()));
            }
            Ok(ToolOutput {
                model_view: "ok".into(),
                ..ToolOutput::default()
            })
        },
    );
    let provider = std::sync::Arc::new(ScriptedProvider::new([
        Response {
            parts: vec![
                ContentPart::Text("Checking file:".into()),
                ContentPart::ToolCall {
                    id: "c1".into(),
                    name: "noop".into(),
                    args: json!({}),
                    replay: None,
                },
            ],
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        },
        Response {
            parts: vec![ContentPart::Text("Done.".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        },
    ]));
    let rt = Runtime::builder(
        provider,
        ModelRef {
            provider: ProviderId("script".into()),
            model: ModelId("test".into()),
        },
    )
    .tools(vec![std::sync::Arc::new(tool)])
    .build()
    .unwrap();
    rt.open_memory().await.unwrap()
}

#[tokio::test]
async fn cleanup_error_does_not_truncate_the_committed_json_stream() {
    let session = tool_session(true).await;
    let mut obs = session.observe();
    let (tx, mut rx) = tokio::io::duplex(1);
    let run = run_to(
        session,
        vec!["hi".into()],
        true,
        false,
        false,
        tx,
        std::future::pending(),
    );
    let mut buf = Vec::new();
    let (result, rev) = tokio::join!(run, async {
        // Don't let stdout make progress until the actor has committed the entire turn.
        loop {
            if let Notice::TurnSettled { rev, .. } = obs.recv().await.unwrap() {
                rx.read_to_end(&mut buf).await.unwrap();
                break rev;
            }
        }
    });
    assert!(result.unwrap_err().to_string().contains("fixture cleanup"));
    let seqs: Vec<_> = std::str::from_utf8(&buf)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|event| event["record"]["seq"].as_u64())
        .collect();
    assert_eq!(seqs, (1..=rev.0).collect::<Vec<_>>());
}

#[tokio::test]
async fn plain_output_separates_multi_step_assistant_text_with_newline() {
    let mut out = Vec::new();
    run_to(
        tool_session(false).await,
        vec!["hi".into()],
        false,
        false,
        false,
        &mut out,
        std::future::pending(),
    )
    .await
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "Checking file:\nDone.\n");
}
