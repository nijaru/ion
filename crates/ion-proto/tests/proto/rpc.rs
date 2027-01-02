use std::io::ErrorKind;

use ion_agent::{CloseMode, ToolOutput, fn_tool};
use ion_proto::rpc::{Command, Reply, Request, Response};
use ion_session::{Entry, Journal, Seq, SessionId, SqliteJournal, TurnOutcome};

use super::*;

#[tokio::test]
async fn invalid_images_are_rejected_before_admission() {
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    for (cmd, mime, data) in [
        ("submit", "image/png", "!".into()),
        ("steer", "image/svg+xml", "AA==".into()),
        ("follow_up", "text/plain", "AA==".into()),
        (
            "submit",
            "image/png",
            "AAAA".repeat(ion_ai::ImageData::PROMPT_BYTES / 3 + 1),
        ),
    ] {
        client.send(json!({"id":"bad", "cmd":cmd, "text":"x", "turn":1, "images":[{"media_type":mime,"data_b64":data}]})).await;
        assert_eq!(client.reply("bad").await["code"], "invalid_request");
    }
    client.send(json!({"id":"status","cmd":"status"})).await;
    assert_eq!(client.reply("status").await["rev"], 0);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn status_reports_session_metadata_and_name_changes_survive_reopen() {
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let rt = Runtime::builder(ScriptedProvider::new([]), model())
        .build()
        .unwrap();
    let mut id = None;
    for (name, update) in [
        (None, Some(Some(" Review "))),
        (Some("Review"), Some(None)),
        (None, None),
    ] {
        let session = rt.open_or_create(&path).await.unwrap();
        let id = id.get_or_insert_with(|| session.id().clone());
        let (mut client, task) = rpc(session, 4096);
        client.send(json!({"id":"s","cmd":"status"})).await;
        let status = client.reply("s").await;
        assert_eq!(status["session_id"], json!(id));
        assert_eq!(status["model"], json!(model()));
        assert_eq!(status.get("effort"), Some(&Value::Null));
        assert_eq!(status.get("name"), Some(&json!(name)));
        if let Some(name) = update {
            client
                .send(json!({"id":"n","cmd":"set_name","name":name}))
                .await;
            assert_eq!(client.reply("n").await["type"], "name_set");
        }
        client.eof().await;
        joined(task).await;
    }
}

#[tokio::test]
async fn controls_require_explicit_values_and_reject_invalid_updates() {
    let dir = Dir::new();
    let rt = Runtime::builder(ScriptedProvider::new([]), model())
        .build()
        .unwrap();
    let session = rt.open_or_create(dir.0.join("journal.db")).await.unwrap();
    let (mut client, task) = rpc(session, 4096);
    for level in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
        client
            .send(json!({"id":"e","cmd":"set_thinking","effort":level}))
            .await;
        assert_eq!(client.reply("e").await["type"], "thinking_set");
        client.send(json!({"id":"s","cmd":"status"})).await;
        assert_eq!(client.reply("s").await["effort"], level);
    }
    for req in [
        json!({"id":"bad","cmd":"set_thinking","effort":"unknown"}),
        json!({"id":"bad","cmd":"set_thinking"}),
        json!({"id":"bad","cmd":"set_name"}),
        json!({"id":"bad","cmd":"set_name","name":"  "}),
    ] {
        client.send(req).await;
        assert_eq!(client.reply("bad").await["type"], "error");
    }
    client.send(json!({"id":"s","cmd":"status"})).await;
    assert_eq!(client.reply("s").await["effort"], "max");
    client
        .send(json!({"id":"reset","cmd":"set_thinking","effort":null}))
        .await;
    assert_eq!(client.reply("reset").await["type"], "thinking_set");
    client.send(json!({"id":"s","cmd":"status"})).await;
    assert_eq!(client.reply("s").await.get("effort"), Some(&Value::Null));
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn status_does_not_mix_pipelined_settings_and_name() {
    let dir = Dir::new();
    let rt = Runtime::builder(ScriptedProvider::new([]), model())
        .build()
        .unwrap();
    let session = rt.open_or_create(dir.0.join("journal.db")).await.unwrap();
    let (mut client, task) = rpc(session, 4096);
    for req in [
        json!({"id":"before","cmd":"status"}),
        json!({"id":"e","cmd":"set_thinking","effort":"high"}),
        json!({"id":"n","cmd":"set_name","name":"new"}),
        json!({"id":"after","cmd":"status"}),
    ] {
        client.send(req).await;
    }
    let before = client.reply("before").await;
    let after = client.reply("after").await;
    assert_eq!(
        (&before["effort"], &before["name"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(after["effort"], "high");
    assert_eq!(after["name"], "new");
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn interrupt_cancels_the_whole_follow_up_queue() {
    let (provider, start, _go) = gated(vec![say("one")]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client
        .send(json!({"id":"a","cmd":"submit","text":"a"}))
        .await;
    started(&start).await;
    for id in ["b", "c"] {
        client
            .send(json!({"id":id,"cmd":"follow_up","text":id}))
            .await;
    }
    client.send(json!({"id":"s","cmd":"status"})).await;
    assert_eq!(client.reply("s").await["active_turn"], 1);
    client.send(json!({"id":"stop","cmd":"interrupt"})).await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (msg, _) = client.find(|m| m["id"].is_string()).await;
        if msg["id"] == "stop" {
            assert_eq!(msg["type"], "interrupted");
        } else {
            assert_eq!(msg["type"], "error");
            assert!(msg["message"].as_str().unwrap().contains("cancelled"));
        }
        ids.push(msg["id"].as_str().unwrap().to_owned());
    }
    ids.sort();
    assert_eq!(ids, ["b", "c", "stop"]);
    client.send(json!({"id":"s","cmd":"status"})).await;
    assert_eq!(client.reply("s").await["active_turn"], Value::Null);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn keyed_retry_bypasses_a_waiting_follow_up() {
    let (provider, start, _go) = gated(vec![say("one")]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    for (id, key) in [("a", "a"), ("head", "a"), ("b", "b"), ("retry", "a")] {
        client
            .send(json!({"id":id,"cmd":"follow_up","key":key,"text":key}))
            .await;
        if id == "a" {
            started(&start).await;
        } else if key == "a" {
            let retry = client.reply(id).await;
            assert_eq!(retry["turn"], 1);
            assert_eq!(retry["existing"], true);
        }
    }
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn follow_up_retries_when_submit_wins_settlement() {
    let (provider, start, go) = gated(vec![say("one"), say("two"), say("three")]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client
        .send(json!({"id":"a","cmd":"submit","text":"a"}))
        .await;
    started(&start).await;
    client
        .send(json!({"id":"b","cmd":"follow_up","text":"b"}))
        .await;
    client.send(json!({"id":"s","cmd":"status"})).await;
    assert_eq!(client.reply("s").await["active_turn"], 1);
    go.add_permits(1);
    client
        .send(json!({"id":"race","cmd":"submit","text":"race"}))
        .await;
    let race = client.reply("race").await;
    assert_eq!(race["turn"], 2, "{race}");
    started(&start).await;
    go.add_permits(1);
    assert_eq!(client.reply("b").await["turn"], 3);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn follow_ups_wait_in_order_without_blocking_status() {
    let (provider, start, go) = gated(vec![say("one"), say("two"), say("three")]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    let id = session.id().clone();
    let (mut client, task) = rpc(session, 4096);
    for key in ["a", "b", "c"] {
        client
            .send(json!({"id":key,"cmd":"follow_up","key":key,"text":key}))
            .await;
        if key == "a" {
            assert_eq!(client.reply(key).await["turn"], 1);
            started(&start).await;
        }
    }
    client.send(json!({"id":"s","cmd":"status"})).await;
    let status = client.reply("s").await;
    assert_eq!(status["session_id"], json!(id));
    assert_eq!(status["active_turn"], 1);
    client.send(json!({"id":"busy","cmd":"compact"})).await;
    let busy = client.reply("busy").await;
    assert_eq!(busy["type"], "error");
    assert_eq!(busy["code"], "runtime");
    for (key, turn) in [("b", 2), ("c", 3)] {
        go.add_permits(1);
        let reply = client.reply(key).await;
        assert_eq!(reply["type"], "admitted");
        assert_eq!(reply["turn"], turn);
        started(&start).await;
    }
    go.add_permits(1);
    client
        .send(json!({"id":"end","cmd":"close","mode":"drain"}))
        .await;
    assert_eq!(client.reply("end").await["type"], "closed");
    joined(task).await;
}

#[tokio::test]
async fn compact_reports_outcome_and_passes_instructions() {
    let script = Arc::new(ScriptedProvider::new([say("answer"), say("summary")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client.send(json!({"id":"empty","cmd":"compact"})).await;
    assert_eq!(client.reply("empty").await["outcome"], "nothing_to_compact");
    client.send(json!({"cmd":"submit","text":"hello"})).await;
    client.find(|m| m["type"] == "turn_settled").await;
    client
        .send(json!({"id":"c","cmd":"compact","instructions":"keep paths"}))
        .await;
    assert_eq!(
        client.reply("c").await,
        json!({"id":"c","type":"compacted","outcome":"compacted"})
    );
    let requests = script.requests();
    let ContentPart::Text(prompt) = &requests[1].messages[0].parts[0] else {
        panic!()
    };
    assert_eq!(
        serde_json::from_str::<Value>(prompt).unwrap()["custom_instructions"],
        "keep paths"
    );
    drop(client);
    joined(task).await;
}

#[tokio::test]
async fn admission_is_immediate_keyed_and_observable() {
    let (provider, start, go) = gated(vec![say("done")]);
    let rt = Runtime::builder(provider, model())
        .system(vec!["private instructions".into()])
        .build()
        .unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    let req = Request {
        id: Some("admit".into()),
        cmd: Command::Submit {
            key: Some(ion_session::RequestKey("key".into())),
            text: "x\u{2028}y\u{2029}z".into(),
            images: vec![],
        },
    };
    let req = serde_json::to_value(req).unwrap();
    client.send(req.clone()).await;
    let mut admission = None;
    let mut context = None;
    while admission.is_none() || context.is_none() {
        let msg = client.recv().await.0;
        if msg["id"] == "admit" {
            admission = Some(msg);
        } else if msg["type"] == "committed" && msg["entry"]["kind"] == "model_context" {
            context = Some(msg);
        }
    }
    let reply: Reply = serde_json::from_value(admission.unwrap()).unwrap();
    let Response::Admitted {
        turn,
        existing: false,
        status: None,
    } = reply.response
    else {
        panic!("{reply:?}")
    };
    started(&start).await;

    let mut retry = req;
    retry["id"] = json!("retry");
    client.send(retry.clone()).await;
    assert_eq!(
        client.reply("retry").await,
        json!({"id":"retry", "type":"admitted", "turn":turn, "existing":true, "status":"active"})
    );
    let mut settled_retry = retry.clone();
    retry["id"] = json!("conflict");
    retry["text"] = json!("different");
    client.send(retry).await;
    assert_eq!(client.reply("conflict").await["type"], "error");

    client.send(json!({"id":"status", "cmd":"status"})).await;
    assert_eq!(client.reply("status").await["active_turn"], json!(turn));
    client
        .send(json!({"id":"entries", "cmd":"entries", "after":0, "limit":10}))
        .await;
    let entries = client.reply("entries").await;
    let mark = &entries["records"][2]["entry"];
    assert_eq!(mark["kind"], "model_context");
    assert!(mark.get("change").is_none());
    assert_eq!(&context.unwrap()["entry"], mark);
    assert_eq!(
        entries["records"][0]["entry"]["input"]["parts"][0]["Text"],
        "x\u{2028}y\u{2029}z"
    );
    go.add_permits(1);
    client
        .find(|m| m["type"] == "committed" && m["entry"]["kind"] == "assistant_committed")
        .await;
    let settled = client.find(|m| m["type"] == "turn_settled").await.0;
    assert_eq!(settled["turn"], json!(turn));
    assert_eq!(settled["outcome"], json!(TurnOutcome::Completed));
    settled_retry["id"] = json!("again");
    client.send(settled_retry).await;
    assert_eq!(
        client.reply("again").await["status"],
        json!({"settled":"Completed"})
    );
    client
        .send(json!({"id":"close", "cmd":"close", "mode":"stop_and_join"}))
        .await;
    assert_eq!(client.reply("close").await["type"], "closed");
    joined(task).await;
}

#[tokio::test]
async fn settlement_identifies_the_interruptible_continuation_during_summary() {
    let (summary, start, _go) = gated(vec![say("summary")]);
    let script = ScriptedProvider::new([response(
        StopReason::ToolUse,
        vec![ContentPart::ToolCall {
            id: "compact".into(),
            name: "compact".into(),
            args: json!({"continue_after_compaction": true}),
            replay: None,
        }],
    )]);
    let rt = Runtime::builder(script, model())
        .tools(vec![Arc::new(ion_agent::CompactTool)])
        .compaction(ion_agent::CompactionPolicy {
            summarizer: Some(ion_agent::ResolvedModel::new(Arc::new(summary), model())),
            ..Default::default()
        })
        .build()
        .unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 64);
    client
        .send(json!({"id":"s","cmd":"submit","text":"finish"}))
        .await;
    started(&start).await;
    let end = client
        .find(|msg| msg["type"] == "turn_settled" || msg["type"] == "lagged")
        .await
        .0;
    assert_eq!(end["type"], "turn_settled", "{end}");
    assert_eq!(end["turn"], 1);
    assert_eq!(end["continuation"], 2);
    client.send(json!({"id":"q","cmd":"status"})).await;
    let status = client.reply("q").await;
    assert_eq!(status["active_turn"], 2);
    assert_eq!(status["compacting"], true);
    client.send(json!({"id":"stop","cmd":"interrupt"})).await;
    assert_eq!(client.reply("stop").await["type"], "interrupted");
    client.send(json!({"id":"after","cmd":"status"})).await;
    let after = client.reply("after").await;
    assert_eq!(after["compacting"], false);
    assert_eq!(after["active_turn"], Value::Null);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn steer_checks_turn_and_interrupt_joins() {
    let (provider, start, _) = gated(vec![]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client
        .send(json!({"id":"s", "cmd":"submit", "text":"start"}))
        .await;
    let turn = client.reply("s").await["turn"].as_u64().unwrap();
    started(&start).await;
    client
        .send(json!({"id":"stale", "cmd":"steer", "turn":turn + 1, "text":"stale"}))
        .await;
    assert_eq!(client.reply("stale").await["type"], "error");
    client
        .send(json!({"id":"steer", "cmd":"steer", "turn":turn, "text":"next"}))
        .await;
    assert_eq!(client.reply("steer").await["type"], "steered");
    client.send(json!({"id":"stop", "cmd":"interrupt"})).await;
    let mut stopped = false;
    loop {
        let msg = client.recv().await.0;
        if msg["type"] == "turn_settled" {
            assert_eq!(msg["outcome"], json!(TurnOutcome::Stopped));
            stopped = true;
        }
        if msg["id"] == "stop" {
            assert_eq!(msg["cleanup_errors"], json!([]));
            break;
        }
    }
    if !stopped {
        assert_eq!(
            client.find(|m| m["type"] == "turn_settled").await.0["outcome"],
            json!(TurnOutcome::Stopped)
        );
    }
    client
        .send(json!({"id":"stale", "cmd":"steer", "turn":turn, "text":"done"}))
        .await;
    assert_eq!(client.reply("stale").await["type"], "error");
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn file_entries_are_byte_bounded_and_resync_after_lag() {
    let parts = |lo, hi| (lo..hi).map(|i: usize| call(&i.to_string())).collect();
    let (provider, start, go) = gated(vec![
        response(StopReason::ToolUse, parts(0, 128)),
        response(StopReason::ToolUse, parts(128, 160)),
        say("done"),
    ]);
    let dispatched = Arc::new(Semaphore::new(0));
    let run = Arc::new(Semaphore::new(0));
    let tool = fn_tool(spec(), {
        let dispatched = dispatched.clone();
        let run = run.clone();
        move |_: Value, _| {
            let run = run.clone();
            dispatched.add_permits(1);
            async move {
                run.acquire().await.unwrap().forget();
                Ok(ToolOutput::default())
            }
        }
    });
    let rt = Runtime::builder(provider, model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let session = rt.open_or_create(&path).await.unwrap();
    let mut obs = session.observe();
    let (mut client, task) = rpc(session, 128);
    client
        .send(json!({"id":"s", "cmd":"submit", "text":"start"}))
        .await;
    assert_eq!(client.reply("s").await["type"], "admitted");
    started(&start).await;
    go.add_permits(1);
    // One model commit publishes the intent burst; do not block stdout through the tool writes.
    started(&dispatched).await;
    let lag = client.find(|m| m["type"] == "lagged").await.0;
    assert!(lag["dropped"].as_u64().unwrap() > 0);

    run.add_permits(160);
    go.add_permits(2);
    let Client { rx, tx, buf } = &mut client;
    let (_, rev) = timeout(DEADLINE, async {
        tokio::join!(
            async {
                while !matches!(
                    obs.recv().await.unwrap(),
                    ion_agent::Notice::TurnSettled { .. }
                ) {}
                write_json_line(tx, &json!({"id":"end", "cmd":"status"}))
                    .await
                    .unwrap();
            },
            async {
                loop {
                    let (msg, _) = recv(rx, buf).await;
                    if msg["id"] == "end" {
                        assert!(msg["active_turn"].is_null());
                        break Seq(msg["rev"].as_u64().unwrap());
                    }
                }
            },
        )
    })
    .await
    .unwrap();
    let mut after = Seq(0);
    let mut oversized = 0;
    let mut count = 0;
    while after < rev {
        client
            .send(json!({"id":"p", "cmd":"entries", "after":after, "limit":37, "max_bytes":1024}))
            .await;
        let (mut msg, n) = client.find(|m| m["id"] == "p").await;
        assert!(n <= 1024, "serialized reply size {n}");
        if msg["type"] == "error" {
            assert_eq!(msg["code"], "entry_too_large");
            assert_eq!(msg["blocked_seq"], after.0 + 1);
            oversized += 1;
            client
                .send(json!({"id":"p", "cmd":"entries", "after":after, "limit":1}))
                .await;
            msg = client.reply("p").await;
        }
        let records: Vec<ion_session::Record> =
            serde_json::from_value(msg["records"].clone()).unwrap();
        assert!(!records.is_empty());
        for rec in records {
            assert_eq!(rec.seq.0, after.0 + 1);
            after = rec.seq;
            count += usize::from(matches!(rec.entry, Entry::ToolResult { .. }));
        }
        assert_eq!(msg["next_after"], json!(after));
    }
    assert_eq!(count, 160);
    assert_eq!(oversized, 2);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn eof_and_broken_stdout_release_lease_with_a_turn_running() {
    for broken in [false, true] {
        let dir = Dir::new();
        let path = dir.0.join("journal.db");
        let (provider, start, _) = gated(vec![]);
        let rt = Runtime::builder(provider, model()).build().unwrap();
        let session = rt.open_or_create(&path).await.unwrap();
        let (mut client, task) = rpc(session, 4096);
        client
            .send(json!({"id":"s", "cmd":"submit", "text":"start"}))
            .await;
        assert_eq!(client.reply("s").await["type"], "admitted");
        started(&start).await;
        assert!(SqliteJournal::open_existing(&path).is_err());
        if broken {
            let Client { rx, mut tx, .. } = client;
            // A separate pair in the stall test exercises independent stream halves.
            drop(rx);
            tx.shutdown().await.unwrap();
            drop(tx);
        } else {
            client.eof().await;
        }
        joined(task).await;
        let db = SqliteJournal::open_existing(&path).unwrap();
        assert!(db.head().unwrap().active.is_none());
    }
}

#[tokio::test]
async fn broken_stdout_with_stdin_still_open_stops_admission() {
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let (provider, start, _) = gated(vec![]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let session = rt.open_or_create(&path).await.unwrap();
    let (mut tx, rx) = duplex(4096);
    let (out, mut client_rx) = duplex(4096);
    let task = tokio::spawn(ion_proto::rpc::serve(session, BufReader::new(rx), out));
    write_json_line(&mut tx, &json!({"id":"s", "cmd":"submit", "text":"start"}))
        .await
        .unwrap();
    started(&start).await;
    client_rx.shutdown().await.unwrap();
    drop(client_rx);
    let _ = write_json_line(&mut tx, &json!({"id":"p", "cmd":"status"})).await;
    joined(task).await;
    let db = SqliteJournal::open_existing(&path).unwrap();
    assert!(db.head().unwrap().active.is_none());
    drop(tx);
}

#[tokio::test]
async fn oversized_and_invalid_lines_are_rejected_and_reader_recovers() {
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    let mut bad = vec![b'x'; MAX_LINE_BYTES + 1];
    bad.extend_from_slice(b"\n{\r\n");
    timeout(DEADLINE, client.tx.write_all(&bad))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(client.recv().await.0["code"], "frame_too_large");
    assert_eq!(client.recv().await.0["code"], "invalid_request");
    // The line fits, but echoing this ID in an admission receipt would not.
    client
        .send(json!({"id":"x".repeat(MAX_LINE_BYTES - 40), "cmd":"submit", "text":"x"}))
        .await;
    let err = client.recv().await.0;
    assert_eq!(err["code"], "invalid_request");
    assert!(err["id"].is_null());
    for req in [
        json!({"cmd":"unknown", "id":"unsupported"}),
        json!({"id":"invalid", "cmd":"submit", "text":42}),
    ] {
        client.send(req.clone()).await;
        let err = client.recv().await.0;
        assert_eq!(err["code"], "invalid_request");
        assert_eq!(err["id"], req["id"]);
    }
    client.send(json!({"id":"status", "cmd":"status"})).await;
    assert_eq!(client.reply("status").await["rev"], 0);
    client.eof().await;
    joined(task).await;

    let mut rx = BufReader::with_capacity(2, &b"one\r\nabcdefg\ntwo\r"[..]);
    let mut buf = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            read_line_lf(&mut rx, &mut buf, 3).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    assert_eq!(
        read_line_lf(&mut rx, &mut buf, 4).await.unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert!(buf.is_empty());
    let mut rx = BufReader::with_capacity(2, &b"one\r\n"[..]);
    assert_eq!(read_line_lf(&mut rx, &mut buf, 4).await.unwrap(), Some(3));
    assert_eq!(&buf, b"one");
}

#[tokio::test]
async fn resume_requires_the_passive_execution_identity_and_is_idle_after_settlement() {
    let rt = Runtime::builder(ScriptedProvider::new([say("recovered")]), model())
        .build()
        .unwrap();
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("recovery".into())).unwrap();
    let head = db.head().unwrap();
    let start = TurnMachine::step(
        &head,
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("resume".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(start.into_plan().unwrap()).unwrap();
    let active = db.head().unwrap().active.unwrap();
    let generation = active.generation;
    drop(db);
    let (mut client, task) = rpc(rt.open_existing(&path).await.unwrap(), 4096);
    client.send(json!({"id":"status", "cmd":"status"})).await;
    let status = client.reply("status").await;
    assert_eq!(status["passive"], true);
    assert_eq!(status["generation"], generation);
    assert_eq!(status["active_turn"], json!(active.turn));
    let resume = json!({
        "id":"ok", "cmd":"resume", "session_id":status["session_id"],
        "turn":active.turn, "expected_generation":generation
    });
    for field in ["session_id", "turn", "expected_generation"] {
        let mut missing = resume.clone();
        missing["id"] = json!(field);
        missing.as_object_mut().unwrap().remove(field);
        client.send(missing).await;
        assert_eq!(client.reply(field).await["code"], "invalid_request");
    }
    for (field, wrong) in [
        ("session_id", json!("foreign")),
        ("turn", json!(active.turn.0 + 1)),
        ("expected_generation", json!(generation + 1)),
    ] {
        let mut stale = resume.clone();
        stale["id"] = json!(field);
        stale[field] = wrong;
        client.send(stale).await;
        assert_eq!(client.reply(field).await["code"], "runtime");
    }
    client.send(json!({"id":"check", "cmd":"status"})).await;
    let unchanged = client.reply("check").await;
    assert_eq!(unchanged["passive"], true);
    assert_eq!(unchanged["rev"], status["rev"]);

    client.send(resume.clone()).await;
    // Settlement can arrive before the resume reply.
    let settled = |m: &Value| m["type"] == "turn_settled";
    let first = client.find(|m| m["id"] == "ok" || settled(m)).await.0;
    let (reply, end) = if settled(&first) {
        (client.reply("ok").await, first)
    } else {
        (first, client.find(settled).await.0)
    };
    assert_eq!(reply["type"], "resumed");
    assert_eq!(reply["turn"], json!(active.turn));
    assert_eq!(end["turn"], json!(active.turn));
    assert_eq!(end["outcome"], json!(TurnOutcome::Completed));
    let mut foreign = resume.clone();
    foreign["id"] = json!("foreign");
    foreign["session_id"] = json!("foreign");
    client.send(foreign).await;
    assert_eq!(client.reply("foreign").await["code"], "runtime");
    client.send(resume).await;
    let idle = client.reply("ok").await;
    assert_eq!(idle["type"], "resumed");
    assert_eq!(idle.get("turn"), Some(&Value::Null));
    client
        .send(
            serde_json::to_value(Request {
                id: Some("close".into()),
                cmd: Command::Close {
                    mode: Some(CloseMode::Drain),
                },
            })
            .unwrap(),
        )
        .await;
    assert_eq!(client.reply("close").await["type"], "closed");
    joined(task).await;
}

#[tokio::test]
async fn eof_releases_a_settled_lease_while_stdout_remains_stalled() {
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let rt = Runtime::builder(ScriptedProvider::new([say("done")]), model())
        .build()
        .unwrap();
    let session = rt.open_or_create(&path).await.unwrap();
    let db = session.history().unwrap();
    let (mut tx, rx) = duplex(4096);
    let (out, stalled) = duplex(1);
    let task = tokio::spawn(ion_proto::rpc::serve(session, BufReader::new(rx), out));
    write_json_line(
        &mut tx,
        &json!({"id":"sub", "cmd":"submit", "text":"start"}),
    )
    .await
    .unwrap();
    timeout(DEADLINE, async {
        loop {
            let head = db.head().unwrap();
            if head.rev.0 > 0 && head.active.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    tx.shutdown().await.unwrap();
    let next = timeout(DEADLINE, async {
        loop {
            if let Ok(next) = SqliteJournal::open_existing(&path) {
                break next;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!task.is_finished());
    assert!(next.head().unwrap().active.is_none());
    drop(stalled);
    joined(task).await;
}

#[tokio::test]
async fn blocked_stdout_reports_lag_before_the_close_reply() {
    let (provider, start, _) = gated(vec![]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    let mut obs = session.observe();
    let (mut client, task) = rpc(session, 64);
    client.send(json!({"cmd":"submit", "text":"start"})).await;
    started(&start).await;
    // Fill every ordinary reply slot without reading stdout. Settlement cannot fit.
    for _ in 0..20 {
        client.send(json!({"cmd":"invalid"})).await;
    }
    client
        .send(json!({"id":"c", "cmd":"close", "mode":"stop_and_join"}))
        .await;
    timeout(DEADLINE, async { while obs.recv().await.is_some() {} })
        .await
        .unwrap();
    let (msg, _) = client
        .find(|m| m["type"] == "lagged" || m["id"] == "c")
        .await;
    assert_eq!(msg["type"], "lagged", "{msg}");
    assert!(msg["dropped"].as_u64().unwrap() > 0);
    assert_eq!(client.reply("c").await["type"], "closed");
    joined(task).await;
}

#[tokio::test]
async fn stop_and_join_close_forwards_settlement_before_reply() {
    let (provider, start, _) = gated(vec![]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client
        .send(json!({"id":"s", "cmd":"submit", "text":"start"}))
        .await;
    let turn = client.reply("s").await["turn"].clone();
    started(&start).await;
    client
        .send(json!({"id":"c", "cmd":"close", "mode":"stop_and_join"}))
        .await;
    let (msg, _) = client
        .find(|m| m["type"] == "turn_settled" || m["id"] == "c")
        .await;
    assert_eq!(msg["outcome"], json!(TurnOutcome::Stopped));
    assert_eq!(msg["turn"], turn);
    assert_eq!(client.reply("c").await["type"], "closed");
    joined(task).await;
}
