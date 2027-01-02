use std::io::ErrorKind;

use ion_agent::{Notice, ToolOutput, fn_tool};
use ion_session::{Seq, TurnOutcome};

use super::*;

#[tokio::test]
async fn truncated_input_preserves_the_frame_and_tool_cleanup_errors() {
    use ion_proto::ProtoError;

    let (rt, start) = failing_cleanup();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client.send(json!({"cmd":"submit", "text":"start"})).await;
    started(&start).await;
    client.tx.write_all(b"{").await.unwrap();
    client.eof().await;
    let err = timeout(DEADLINE, task).await.unwrap().unwrap().unwrap_err();
    let ProtoError::WithCleanup { primary, cleanup } = err else {
        panic!("expected both failures, got {err}");
    };
    assert!(matches!(*primary, ProtoError::Io(err) if err.kind() == ErrorKind::UnexpectedEof));
    assert!(cleanup.to_string().contains("cleanup failed in fixture"));
}

#[tokio::test]
async fn unterminated_submit_does_not_commit() {
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let (mut client, task) = rpc(rt.open_or_create(&path).await.unwrap(), 4096);
    client
        .tx
        .write_all(br#"{"cmd":"submit","text":"truncated"}"#)
        .await
        .unwrap();
    client.eof().await;
    let err = timeout(DEADLINE, task).await.unwrap().unwrap().unwrap_err();
    assert!(
        matches!(err, ion_proto::ProtoError::Io(err) if err.kind() == ErrorKind::UnexpectedEof)
    );
    assert_eq!(
        SqliteJournal::open_existing(&path)
            .unwrap()
            .head()
            .unwrap()
            .rev,
        Seq(0)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn detached_reads_reject_replaced_session_directory() {
    check_replacement(false).await;
    check_replacement(true).await;
}

#[cfg(unix)]
async fn check_replacement(same_id: bool) {
    use std::fs;

    let dir = Dir::new();
    let live = dir.0.join("live");
    let next = dir.0.join("next");
    fs::create_dir(&live).unwrap();
    fs::create_dir(&next).unwrap();
    let rt = Runtime::builder(ScriptedProvider::new([say("other")]), model())
        .build()
        .unwrap();
    let session = rt.open_or_create(live.join("journal.db")).await.unwrap();
    let binding = session.history_binding().unwrap();
    let path = next.join("journal.db");
    // A restored copy can carry the same logical session ID.
    if same_id {
        drop(SqliteJournal::open_new(&path, session.id().clone()).unwrap());
    }
    let replacement = rt.open_or_create(&path).await.unwrap();
    replacement.prompt("replacement").await.unwrap();
    replacement.close().await.unwrap();
    fs::rename(&live, dir.0.join("old")).unwrap();
    fs::rename(next, live).unwrap();

    assert!(
        ion_session::SqliteHistory::open(binding.path())
            .unwrap()
            .rev()
            .unwrap()
            > Seq(0)
    );
    assert!(binding.open().is_err());
    assert!(session.history().is_err());
    let err = session
        .artifact_slice(ion_session::ArtifactId("missing".into()), 0, 1)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("history source changed"));

    let (mut client, task) = rpc(session, 4096);
    client
        .send(json!({"cmd":"entries","after":0,"limit":10}))
        .await;
    let (reply, _) = client.recv().await;
    assert_eq!(reply["code"], "runtime");
    assert!(reply.get("records").is_none());
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn entries_budget_counts_the_envelope_and_lf() {
    let rt = Runtime::builder(ScriptedProvider::new([say("done")]), model())
        .build()
        .unwrap();
    let session = rt.open_memory().await.unwrap();
    session.prompt("x".repeat(1024)).await.unwrap();
    let (mut client, task) = rpc(session, 4096);
    let mut req = json!({"id":"page\"λ", "cmd":"entries", "after":0, "limit":1});
    client.send(req.clone()).await;
    let (page, n) = client.recv().await;
    assert_eq!(page["next_after"], 1);

    req["max_bytes"] = json!(n);
    client.send(req.clone()).await;
    assert_eq!(client.recv().await, (page.clone(), n));

    req["max_bytes"] = json!(n - 1);
    req["limit"] = json!(2);
    client.send(req.clone()).await;
    let (part, size) = client.recv().await;
    assert_eq!(part["records"], page["records"]);
    assert_eq!(part["truncated_frame"], true);
    assert_eq!(size, n - 1);

    req["limit"] = json!(1);
    client.send(req.clone()).await;
    let (err, _) = client.recv().await;
    assert_eq!(err["code"], "entry_too_large");
    assert_eq!(err["blocked_seq"], 1);
    assert_eq!(err["id"], req["id"]);

    req["limit"] = json!(0);
    req["after"] = json!(1234567890u64);
    req["max_bytes"] = json!(0);
    client.send(req.clone()).await;
    let (err, _) = client.recv().await;
    assert_eq!(err["code"], "page_budget");
    let min = err["min_bytes"].as_u64().unwrap() as usize;

    req["max_bytes"] = json!(min - 1);
    client.send(req.clone()).await;
    assert_eq!(client.recv().await.0, err);
    req["max_bytes"] = json!(min);
    client.send(req.clone()).await;
    let (empty, n) = client.recv().await;
    assert_eq!(empty["records"], json!([]));
    assert_eq!(n, min);

    req["after"] = json!(0);
    req["limit"] = json!(1);
    req["max_bytes"] = json!(min - 9);
    client.send(req).await;
    let (err, size) = client.recv().await;
    assert_eq!(err["blocked_seq"], 1);
    assert!(size <= min - 9);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn memory_reads_include_prior_commits_and_recover_from_notice_lag() {
    let parts = |lo, hi| (lo..hi).map(|i: usize| call(&i.to_string())).collect();
    let (provider, start, go) = gated(vec![
        say("prior"),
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
    let session = rt.open_memory().await.unwrap();
    go.add_permits(1);
    session.prompt("prior").await.unwrap();
    let (prior, _) = session.status().await.unwrap();
    let mut obs = session.observe();
    let (mut client, task) = rpc(session, 128);
    client.send(json!({"id":"prior", "cmd":"status"})).await;
    assert_eq!(client.reply("prior").await["rev"], prior.0);

    client
        .send(json!({"id":"s", "cmd":"submit", "text":"burst"}))
        .await;
    started(&start).await;
    go.add_permits(1);
    // Hold the batch gated while the client drains: not reading the 128-byte
    // duplex lets the burst outlast the output pump's per-frame timeout,
    // which tears the transport down mid-frame.
    started(&dispatched).await;
    assert!(
        client.find(|m| m["type"] == "lagged").await.0["dropped"]
            .as_u64()
            .unwrap()
            > 0
    );
    run.add_permits(160);
    go.add_permits(2);
    let Client { rx, tx, buf } = &mut client;
    let end = timeout(DEADLINE, async {
        tokio::join!(
            async {
                while !matches!(obs.recv().await, Some(Notice::TurnSettled { .. })) {}
                write_json_line(tx, &json!({"id":"end", "cmd":"status"}))
                    .await
                    .unwrap();
            },
            async {
                loop {
                    let (msg, _) = recv(rx, buf).await;
                    if msg["id"] == "end" {
                        break msg;
                    }
                }
            },
        )
    })
    .await
    .unwrap()
    .1;
    let rev = end["rev"].as_u64().unwrap();
    assert!(rev > 256);
    assert_eq!(end["active_turn"], Value::Null);
    client
        .send(json!({"id":"p", "cmd":"entries", "after":0, "limit":rev}))
        .await;
    let out = client.reply("p").await;
    let records = out["records"].as_array().unwrap();
    assert_eq!(records.len() as u64, rev);
    for (i, rec) in records.iter().enumerate() {
        assert_eq!(rec["seq"], i + 1);
    }
    assert_eq!(out["next_after"], rev);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn drain_close_finishes_a_turn_that_predates_rpc() {
    for eof in [false, true] {
        let dir = Dir::new();
        let path = dir.0.join("journal.db");
        let (provider, start, go) = gated(vec![say("done")]);
        let rt = Runtime::builder(provider, model()).build().unwrap();
        let session = rt.open_or_create(&path).await.unwrap();
        let turn = session
            .submit(Message {
                role: Role::User,
                parts: vec![ContentPart::Text("start".into())],
            })
            .await
            .unwrap()
            .turn();
        started(&start).await;
        let (mut client, task) = rpc(session, 4096);
        client.send(json!({"id":"status", "cmd":"status"})).await;
        assert_eq!(client.reply("status").await["active_turn"], turn.0);
        client
            .send(json!({"id":"close", "cmd":"close", "mode":"drain"}))
            .await;
        let outcome = if eof {
            client.eof().await;
            TurnOutcome::Stopped
        } else {
            go.add_permits(1);
            TurnOutcome::Completed
        };
        assert_eq!(client.reply("close").await["type"], "closed");
        joined(task).await;
        let db = SqliteJournal::open_existing(&path).unwrap();
        assert!(db.head().unwrap().active.is_none());
        let last = db.all_records().unwrap().pop().unwrap();
        assert!(
            matches!(last.entry, ion_session::Entry::TurnEnded { outcome: actual, .. } if actual == outcome)
        );
    }
}

#[tokio::test]
async fn burst_delivers_each_mutation_reply() {
    let rt = Runtime::builder(ScriptedProvider::new([say("done")]), model())
        .build()
        .unwrap();
    let (mut tx, rx) = duplex(16384);
    for i in 0..80 {
        write_json_line(
            &mut tx,
            &json!({"id":i.to_string(), "cmd":"submit", "key":"same", "text":"start"}),
        )
        .await
        .unwrap();
    }
    write_json_line(&mut tx, &json!({"id":"close", "cmd":"close"}))
        .await
        .unwrap();
    let (mut client, _, out) = Client::connect(256);
    let session = rt.open_memory().await.unwrap();
    let task = tokio::spawn(ion_proto::rpc::serve(session, BufReader::new(rx), out));
    // Dispatch is concurrent (ids correlate replies), so completion order
    // is not submission order; exactly one duplicate-key submit starts the
    // turn and the other 79 resolve as existing against it.
    let mut seen = std::collections::HashSet::new();
    let mut fresh = 0;
    for _ in 0..80 {
        let msg = client.find(|m| m["id"].is_string()).await.0;
        assert_eq!(msg["type"], "admitted");
        assert!(
            seen.insert(msg["id"].as_str().unwrap().to_string()),
            "duplicate reply id"
        );
        if msg["existing"].as_bool() == Some(false) {
            fresh += 1;
        }
    }
    assert_eq!(seen.len(), 80);
    assert_eq!(fresh, 1);
    assert_eq!(client.reply("close").await["type"], "closed");
    joined(task).await;
}

#[tokio::test]
async fn broken_stdout_escalates_drain_while_stdin_stays_open() {
    use tokio::io::AsyncReadExt;

    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let (provider, start, _) = gated(vec![]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let session = rt.open_or_create(&path).await.unwrap();
    session
        .submit(Message {
            role: Role::User,
            parts: vec![ContentPart::Text("start".into())],
        })
        .await
        .unwrap();
    started(&start).await;

    let (mut tx, rx) = duplex(1);
    let (out, mut client_rx) = duplex(1);
    let task = tokio::spawn(ion_proto::rpc::serve(session, BufReader::new(rx), out));
    timeout(DEADLINE, async {
        write_json_line(&mut tx, &json!({"cmd":"status"}))
            .await
            .unwrap();
        client_rx.read_u8().await.unwrap();
        write_json_line(&mut tx, &json!({"cmd":"close","mode":"drain"}))
            .await
            .unwrap();
        // The second byte fits only once the post-close reader consumes the first.
        tx.write_all(b"  ").await.unwrap();
    })
    .await
    .unwrap();
    drop(client_rx);
    joined(task).await;
    let db = SqliteJournal::open_existing(&path).unwrap();
    let last = db.all_records().unwrap().pop().unwrap();
    assert!(matches!(
        last.entry,
        ion_session::Entry::TurnEnded {
            outcome: TurnOutcome::Stopped,
            ..
        }
    ));
}

#[tokio::test]
async fn asynchronous_commit_failure_emits_fatal_with_stdin_open() {
    let dir = Dir::new();
    let path = dir.0.join("journal.db");
    let (provider, start, go) = gated(vec![say("done")]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let (mut client, task) = rpc(rt.open_or_create(&path).await.unwrap(), 8192);
    client
        .send(json!({"id":"submit","cmd":"submit","text":"start"}))
        .await;
    assert_eq!(client.reply("submit").await["type"], "admitted");
    started(&start).await;

    // Defer the failure until COMMIT so the actor loses a definite acknowledgment.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("
        CREATE TABLE fault_parent (id INTEGER PRIMARY KEY);
        CREATE TABLE fault_child (id INTEGER REFERENCES fault_parent(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_commit AFTER INSERT ON entries
        BEGIN INSERT INTO fault_child VALUES (1); END;
    ").unwrap();
    drop(db);
    go.add_permits(1);

    let msg = client.find(|msg| msg["type"] == "fatal").await.0;
    assert_eq!(msg["code"], "commit_uncertain");
    assert!(
        msg["message"]
            .as_str()
            .unwrap()
            .contains("commit outcome uncertain")
    );
    joined(task).await;
}

#[tokio::test]
async fn entries_opt_in_can_advance_past_a_record_larger_than_the_frame() {
    use ion_proto::{
        framing::MAX_LINE_BYTES,
        rpc::{Reply, Response},
    };
    let dir = Dir::new();
    let rt = Runtime::builder(ScriptedProvider::new([say("done")]), model())
        .build()
        .unwrap();
    let session = rt.open_or_create(dir.0.join("journal.db")).await.unwrap();
    session
        .prompt("x".repeat(MAX_LINE_BYTES + 1))
        .await
        .unwrap();
    let rec = session
        .history()
        .unwrap()
        .page(Seq(0), 1)
        .unwrap()
        .remove(0);
    let bytes = serde_json::to_vec(&rec).unwrap().len();
    let (mut client, task) = rpc(session, 4096);
    let mut req = json!({"id":"big", "cmd":"entries", "after":0, "limit":8});
    client.send(req.clone()).await;
    let err = client.reply("big").await;
    assert_eq!(err["code"], "entry_too_large");
    assert_eq!(err["blocked_seq"], 1);

    req["summarize_oversized"] = json!(true);
    req["max_bytes"] = json!(110);
    client.send(req.clone()).await;
    let err = client.reply("big").await;
    assert_eq!(err["code"], "page_budget");
    req["max_bytes"] = err["min_bytes"].clone();
    client.send(req.clone()).await;
    let (val, n) = client.recv().await;
    assert_eq!(Some(n as u64), req["max_bytes"].as_u64());
    let Reply {
        response:
            Response::Entries {
                records,
                oversized,
                next_after,
                truncated_frame,
            },
        ..
    } = serde_json::from_value(val).unwrap()
    else {
        panic!("expected an entries page");
    };
    assert!(records.is_empty() && truncated_frame);
    assert_eq!(next_after, rec.seq);
    let [summary] = oversized.as_slice() else {
        panic!("expected one summary");
    };
    assert_eq!(summary.seq, rec.seq);
    assert_eq!(summary.kind, "turn_started");
    assert_eq!(summary.turn, Some(ion_session::TurnId(1)));
    assert_eq!(summary.bytes, bytes);
    assert!(summary.artifact_id.is_none());

    req["after"] = json!(next_after);
    req["max_bytes"] = Value::Null;
    client.send(req).await;
    let page = client.reply("big").await;
    assert!(page.get("oversized").is_none());
    assert_eq!(page["records"][0]["seq"], 2);
    assert!(page["next_after"].as_u64().unwrap() > next_after.0);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn live_and_settled_notifications_carry_the_revision_cut() {
    let rt = Runtime::builder(ScriptedProvider::new([say("done")]), model())
        .build()
        .unwrap();
    let (mut client, task) = rpc(rt.open_memory().await.unwrap(), 4096);
    client
        .send(json!({"id":"s","cmd":"submit","text":"hi"}))
        .await;
    let mut admitted = None;
    let mut settled = None;
    let mut live = Vec::new();
    while admitted.is_none() || settled.is_none() {
        let (msg, _) = client.recv().await;
        match msg["type"].as_str() {
            Some("admitted") if msg["id"] == "s" => admitted = Some(msg),
            Some("live") => live.push(msg),
            Some("turn_settled") => settled = Some(msg),
            _ => {}
        }
    }
    let admitted = admitted.unwrap();
    let settled = settled.unwrap();
    let turn = &admitted["turn"];
    assert_eq!(&settled["turn"], turn);
    let settled_rev = settled["rev"].as_u64().unwrap();
    for msg in live {
        assert_eq!(&msg["turn"], turn);
        let rev = msg["rev"].as_u64().unwrap();
        assert!(rev > 0 && rev <= settled_rev, "{msg}");
    }
    client.send(json!({"id":"c","cmd":"close"})).await;
    assert_eq!(client.reply("c").await["type"], "closed");
    joined(task).await;
}

#[tokio::test]
async fn shutdown_and_interrupt_join_blocked_tool_restoration() {
    use ion_agent::{CancellationToken, RestoreTools};
    use ion_session::SessionId;

    struct Gate {
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
    }
    impl RestoreTools for Gate {
        fn restore(
            &self,
            _names: Vec<String>,
            cancel: CancellationToken,
        ) -> ion_agent::RestoredTools<'_> {
            let entered = self.entered.clone();
            let release = self.release.clone();
            Box::pin(async move {
                entered.add_permits(1);
                // Honor cancellation like a real restorer: discovery stops
                // when the token fires, without needing the gate release.
                tokio::select! {
                    permitted = release.acquire() => {
                        let _permit = permitted.map_err(|_| ion_agent::ToolError::Failed("gate closed".into()))?;
                    }
                    _ = cancel.cancelled() => {}
                }
                Ok(vec![])
            })
        }
    }

    for mode in ["interrupt", "eof", "stop_and_join"] {
        let entered = Arc::new(Semaphore::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let rt = Runtime::builder(ScriptedProvider::new([say("recovered")]), model())
            .build()
            .unwrap()
            .with_tool_restorer(Arc::new(Gate {
                entered: entered.clone(),
                release: gate.clone(),
            }));
        let dir = Dir::new();
        let path = dir.0.join("journal.db");
        let mut db = SqliteJournal::open_new(&path, SessionId("recovery-lane".into())).unwrap();
        let start = TurnMachine::step(
            &db.head().unwrap(),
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
        drop(db);

        let (mut client, task) = rpc(rt.open_existing(&path).await.unwrap(), 4096);
        client
            .send(json!({
                "id":"r", "cmd":"resume", "session_id":"recovery-lane",
                "turn":active.turn, "expected_generation":active.generation
            }))
            .await;
        // Wait until restoration is actually in flight, so the interrupt
        // deterministically races a registered recovery job, not the mailbox.
        let _entered = timeout(DEADLINE, entered.acquire()).await.unwrap().unwrap();
        match mode {
            "eof" => {
                client.eof().await;
                joined(task).await;
                assert!(SqliteJournal::open_existing(&path).is_ok());
                continue;
            }
            "stop_and_join" => {
                client
                    .send(json!({"id":"c","cmd":"close","mode":"stop_and_join"}))
                    .await;
                assert_eq!(client.reply("c").await["type"], "closed");
                joined(task).await;
                assert!(SqliteJournal::open_existing(&path).is_ok());
                continue;
            }
            _ => {}
        }
        client.send(json!({"id":"i","cmd":"interrupt"})).await;
        // The gate is still shut: with sequential dispatch the interrupt reply
        // could not arrive until restoration finished (i.e. never, here).
        // Both replies are collected without discarding either: the resume
        // error lands before the joined interrupt report.
        let mut replies = std::collections::HashMap::new();
        while !replies.contains_key("r") || !replies.contains_key("i") {
            let (m, _) = client.recv().await;
            if let Some(id) = m["id"].as_str() {
                replies.insert(id.to_string(), m);
            }
        }
        assert_eq!(replies["i"]["type"], "interrupted", "{}", replies["i"]);
        assert_eq!(replies["r"]["type"], "error", "{}", replies["r"]);
        client.send(json!({"id":"c","cmd":"close"})).await;
        assert_eq!(client.reply("c").await["type"], "closed");
        joined(task).await;
    }
}
