use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::io::AsyncWrite;

use super::*;

#[tokio::test]
async fn truncated_prompt_input_keeps_framing_and_cleanup_failures() {
    let (rt, start) = failing_cleanup();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    client.send(prompt("p", &id, "work")).await;
    started(&start).await;
    client.tx.write_all(b"{").await.unwrap();
    client.eof().await;
    let err = timeout(DEADLINE, task).await.unwrap().unwrap().unwrap_err();
    let ion_proto::ProtoError::WithCleanup { primary, cleanup } = err else {
        panic!("expected both failures, got {err}");
    };
    assert!(
        matches!(*primary, ion_proto::ProtoError::Io(err) if err.kind() == io::ErrorKind::UnexpectedEof)
    );
    assert!(cleanup.to_string().contains("cleanup failed in fixture"));
}

#[tokio::test]
async fn method_direction_and_raw_id_round_trip() {
    let script = Arc::new(ScriptedProvider::new([say("first"), say("second")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;

    client
        .send(json!({"jsonrpc":"2.0", "method":"session/prompt",
        "params":{"sessionId":id,"prompt":[{"type":"text","text":"ignore"}]}}))
        .await;
    client
        .send(
            json!({"jsonrpc":"2.0", "id":null, "method":"session/cancel",
        "params":{"sessionId":id}}),
        )
        .await;
    let msg = client.recv().await.0;
    assert_eq!(msg["error"]["code"], -32600);
    assert!(msg.get("id").is_some_and(Value::is_null));
    assert!(script.requests().is_empty());

    for raw in [
        "null",
        "123456789012345678901234567890.123e+004",
        r#""\u0061""#,
    ] {
        let params = json!({"sessionId":id,"prompt":[{"type":"text","text":"work"}]});
        let req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{raw},\"method\":\"session/prompt\",\"params\":{params}}}\n"
        );
        client.tx.write_all(req.as_bytes()).await.unwrap();
        let (msg, _) = client.find(|m| m.get("id").is_some()).await;
        assert!(
            std::str::from_utf8(&client.buf)
                .unwrap()
                .contains(&format!("\"id\":{raw},"))
        );
        if raw.starts_with('"') {
            assert_eq!(msg["error"]["code"], -32603);
        } else {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
        }
    }
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn load_rejects_a_replacement_before_host_cleanup() {
    check_replacement(Replacement::Delegated).await;
    check_replacement(Replacement::Peer).await;
    #[cfg(unix)]
    check_replacement(Replacement::Copy).await;
}

#[derive(Clone, Copy)]
enum Replacement {
    Delegated,
    Peer,
    #[cfg(unix)]
    Copy,
}

fn peer_journal(path: &std::path::Path, external: &str) {
    use ion_session::{AgentBinding, CommitPlan, Entry, SessionId};
    let mut db = SqliteJournal::open_new(path, SessionId("root".into())).unwrap();
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let start = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("test".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap()
    .into_plan()
    .unwrap();
    db.commit(start).unwrap();
    let head = db.head().unwrap();
    let active = head.active.as_ref().unwrap();
    db.commit(CommitPlan::new(
        &head,
        vec![Entry::AgentPrompt {
            turn: active.turn,
            attempt: active.in_flight_attempt.unwrap(),
            binding: Some(AgentBinding {
                owner: head.session.clone(),
                workspace: None,
                provider: model().provider,
                peer_id: "peer".into(),
                external_session_id: external.into(),
            }),
        }],
    ))
    .unwrap();
}

async fn check_replacement(kind: Replacement) {
    use ion_session::{DelegationOrigin, OccurrenceId, Seq, SessionId};

    let dir = Dir::new();
    let path = make_path(&dir, "ca");
    if matches!(kind, Replacement::Peer) {
        peer_journal(&path, "selected");
    } else {
        drop(SqliteJournal::open_new(&path, SessionId("root".into())).unwrap());
    }
    let factory = SessionFactory::with_runtime_cleanup(Some(dir.0.clone()), move |cwd, saved| {
        // Replace the detached selection with the same ID, revision and model.
        let saved = saved.unwrap();
        let replacement = path.with_extension("new");
        match kind {
            Replacement::Delegated => drop(SqliteJournal::open_new_delegated(
                &replacement,
                saved.head.session,
                None,
                DelegationOrigin {
                    parent: SessionId("parent".into()),
                    occurrence: OccurrenceId {
                        seq: Seq(1),
                        idx: 0,
                    },
                },
            )?),
            Replacement::Peer => {
                peer_journal(&replacement, "other");
                let other = ion_session::SqliteHistory::open(&replacement)?.reopen_state()?;
                assert_ne!(saved.digest, other.digest);
                let mut expected = saved.identity();
                expected.digest = other.digest;
                assert_ne!(expected, other.identity());
                expected.agent = other.head.agent.clone();
                assert_eq!(expected, other.identity());
            }
            #[cfg(unix)]
            Replacement::Copy => {
                std::fs::copy(&path, &replacement)?;
            }
        }
        std::fs::rename(replacement, &path)?;
        let rt = Runtime::builder(ScriptedProvider::default(), model())
            .cwd(cwd)
            .build()?;
        let path = path.clone();
        Ok((rt, move || async move {
            // The rejected owner must have joined before releasing host resources.
            let _writer = SqliteJournal::open_existing(path)?;
            Err(io::Error::other("fixture cleanup failed").into())
        }))
    });
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(factory, rx, tx));
    init(&mut client).await;
    client.send(load(&dir, json!("ca"))).await;
    let reply = client.reply("load").await;
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("changed while opening"), "{message}");
    assert!(message.contains("fixture cleanup failed"), "{message}");
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn failed_load_keeps_prior_binding_and_releases_candidate() {
    let dir = Dir::new();
    let target = "ca";
    let path = make_path(&dir, target);
    let script = ScriptedProvider::new([
        say("saved"),
        say("saved"),
        say("saved"),
        say("first"),
        say("still bound"),
    ]);
    let rt = Runtime::builder(script, model()).build().unwrap();
    let bad = rt.open_or_create(&path).await.unwrap();
    for _ in 0..3 {
        bad.prompt("saved").await.unwrap();
    }
    bad.close().await.unwrap();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;

    client.send(prompt("first", &id, "first")).await;
    assert_eq!(
        client.reply("first").await["result"]["stopReason"],
        "end_turn"
    );
    client.send(load(&dir, id.clone())).await;
    let msg = client
        .find(|m| m["method"] == "session/update" || m["id"] == "load")
        .await
        .0;
    assert_eq!(msg["params"]["sessionId"], id);
    assert_eq!(client.reply("load").await["result"], json!({}));

    let mut wrong_cwd = load(&dir, id.clone());
    wrong_cwd["params"]["cwd"] = json!(dir.0.join("different"));
    client.send(wrong_cwd).await;
    assert_eq!(client.reply("load").await["error"]["code"], -32602);

    client.send(load(&dir, json!("invalid/id"))).await;
    assert_eq!(client.reply("load").await["error"]["code"], -32602);
    // Cancel the candidate load in the same batch so replay fails after opening its journal.
    let batch = format!(
        "{}\n{}\n",
        load(&dir, json!(target)),
        cancel(&json!(target))
    );
    client.tx.write_all(batch.as_bytes()).await.unwrap();
    assert_eq!(client.reply("load").await["error"]["code"], -32603);
    let _db = SqliteJournal::open_existing(&path).unwrap();
    client.send(prompt("again", &id, "again")).await;
    assert_eq!(
        client.reply("again").await["result"]["stopReason"],
        "end_turn"
    );
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn oversized_tool_call_args_are_omitted_without_dropping_connection() {
    let rt = Runtime::builder(
        ScriptedProvider::new([
            response(
                StopReason::ToolUse,
                vec![ContentPart::ToolCall {
                    id: "call_big".into(),
                    name: "big".into(),
                    args: json!({"payload": "a".repeat(MAX_LINE_BYTES)}),
                    replay: None,
                }],
            ),
            say("done"),
        ]),
        model(),
    )
    .build()
    .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    client.send(prompt("big", &id, "run")).await;
    let mut saw_omitted = false;
    loop {
        let (msg, n) = client.recv().await;
        assert!(n <= MAX_LINE_BYTES);
        if msg["id"] == "big" {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        let u = &msg["params"]["update"];
        if u["sessionUpdate"] == "tool_call" && u["rawInput"]["_omitted"].is_string() {
            saw_omitted = true;
        }
    }
    assert!(saw_omitted);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn blocked_replay_handles_cancel_and_eof() {
    for eof in [false, true] {
        let dir = Dir::new();
        let target = "ca";
        let path = make_path(&dir, target);
        let rt = Runtime::builder(
            ScriptedProvider::new((0..40).map(|_| say("saved"))),
            model(),
        )
        .build()
        .unwrap();
        let saved = rt.open_or_create(&path).await.unwrap();
        for _ in 0..40 {
            saved.prompt("saved").await.unwrap();
        }
        saved.close().await.unwrap();
        let (mut client, rx, tx) = Client::connect(512);
        let (tx, stall) = tracked(tx);
        let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
        init(&mut client).await;
        let id = new(&mut client, &dir).await;
        let active = dir.0.join(id.as_str().unwrap()).join("journal.db");

        client.send(load(&dir, json!(target))).await;
        started(&stall).await;
        assert!(SqliteJournal::open_existing(&path).is_err());
        if eof {
            client.eof().await;
        } else {
            client.send(cancel(&json!(target))).await;
        }
        let _db = writer_released(&path).await;
        if eof {
            let _db = writer_released(&active).await;
            drop(client);
        } else {
            assert!(SqliteJournal::open_existing(&active).is_err());
            assert_eq!(
                client.reply("load").await["error"]["message"],
                "session load cancelled"
            );
            client.eof().await;
        }
        joined(task).await;
    }
}

#[tokio::test]
async fn blocked_prompt_cancels_before_stdout_resumes_and_sends_final_updates_first() {
    check_blocked_cancel(false).await;
}

#[tokio::test]
async fn blocked_prompt_sends_final_updates_before_cleanup_error() {
    check_blocked_cancel(true).await;
}

#[tokio::test]
async fn cancel_during_output_drain_preserves_committed_max_tokens() {
    // More chunks than the output queue can hold, even after the writer stalls.
    let parts = (0..64)
        .map(|i| ContentPart::Text(format!("chunk {i}")))
        .collect();
    let script = ScriptedProvider::new([response(StopReason::MaxTokens, parts)]);
    let rt = Runtime::builder(script, model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(512);
    let (tx, stall) = tracked(tx);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    let settlement = watch_settlement(&dir, &id);
    client.send(prompt("p", &id, "work")).await;
    started(&stall).await;
    settlement.await.unwrap();
    tokio::time::resume();
    client.send(cancel(&id)).await;

    for i in 0..64 {
        let msg = client.recv().await.0;
        assert_eq!(
            msg["params"]["update"]["content"]["text"],
            format!("chunk {i}")
        );
    }
    let reply = client.recv().await.0;
    assert_eq!(reply["id"], "p");
    assert_eq!(reply["result"]["stopReason"], "max_tokens");
    client.eof().await;
    joined(task).await;
}

// Deliberately withhold stdout until the journal commits. Keep the
// transport clock paused during that barrier: a blocking task inhibits
// Tokio's auto-advance, and its own deadline uses real time.
fn watch_settlement(dir: &Dir, id: &Value) -> tokio::task::JoinHandle<()> {
    let path = dir.0.join(id.as_str().unwrap()).join("journal.db");
    tokio::time::pause();
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + DEADLINE;
        let db = SqliteHistory::open(path).unwrap();
        let mut after = ion_session::Seq(0);
        loop {
            for rec in db.page(after, 128).unwrap() {
                if matches!(rec.entry, ion_session::Entry::TurnEnded { .. }) {
                    return;
                }
                after = rec.seq;
            }
            assert!(std::time::Instant::now() < deadline, "turn did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
    })
}

async fn check_blocked_cancel(fail_cleanup: bool) {
    let starts = Arc::new(Semaphore::new(0));
    let exits = Arc::new(Semaphore::new(0));
    let run = {
        let (starts, exits) = (starts.clone(), exits.clone());
        move |_: Value, ctx: ion_agent::ToolContext| {
            let (starts, exits) = (starts.clone(), exits.clone());
            async move {
                starts.add_permits(1);
                ctx.cancel.cancelled().await;
                exits.add_permits(1);
                if fail_cleanup {
                    return Err(ToolError::Cleanup("blocked cleanup".into()));
                }
                Err(ToolError::Cancelled)
            }
        }
    };
    let parts = (0..64).map(|i| call(&i.to_string())).collect();
    let script = ScriptedProvider::new([response(StopReason::ToolUse, parts)]);
    let rt = Runtime::builder(script, model())
        .tools(vec![Arc::new(fn_tool(spec(), run))])
        .build()
        .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(512);
    let (tx, stall) = tracked(tx);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    let settlement = watch_settlement(&dir, &id);
    client.send(prompt("p", &id, "work")).await;
    started(&starts).await;
    started(&stall).await;

    client.send(cancel(&id)).await;
    started(&exits).await;
    // Keep stdout blocked until settlement can overtake the queued tool updates.
    settlement.await.unwrap();
    tokio::time::resume();
    let mut pending = std::collections::HashSet::new();
    let mut finished = 0;
    loop {
        let (msg, _) = match try_recv(&mut client.rx, &mut client.buf).await {
            Ok(frame) => frame,
            Err(err) => {
                drop(client);
                let server = timeout(DEADLINE, task).await;
                panic!("after {finished} tool results: {err}; ACP server: {server:?}");
            }
        };
        if msg["id"] == "p" {
            if fail_cleanup {
                assert_eq!(msg["error"]["code"], -32603, "{msg}");
            } else {
                assert_eq!(msg["result"]["stopReason"], "cancelled");
            }
            break;
        }
        let update = &msg["params"]["update"];
        match update["status"].as_str() {
            Some("pending") => assert!(pending.insert(update["toolCallId"].clone())),
            Some("failed") => {
                assert!(pending.remove(&update["toolCallId"]));
                finished += 1;
            }
            _ => {}
        }
    }
    assert_eq!(finished, 64);
    client.eof().await;
    if fail_cleanup {
        let err = timeout(DEADLINE, task).await.unwrap().unwrap().unwrap_err();
        assert!(err.to_string().contains("blocked cleanup"));
    } else {
        joined(task).await;
    }
}

async fn new(client: &mut Client, dir: &Dir) -> Value {
    client.send(req("new", "session/new", setup(dir))).await;
    client.reply("new").await["result"]["sessionId"].clone()
}

fn load(dir: &Dir, id: Value) -> Value {
    let mut params = setup(dir);
    params["sessionId"] = id;
    req("load", "session/load", params)
}

fn cancel(id: &Value) -> Value {
    json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":id}})
}

fn make_path(dir: &Dir, id: &str) -> PathBuf {
    let parent = dir.0.join(id);
    std::fs::create_dir(&parent).unwrap();
    let cwd = dir.0.canonicalize().unwrap();
    std::fs::write(parent.join("cwd"), cwd.as_os_str().as_encoded_bytes()).unwrap();
    parent.join("journal.db")
}

async fn writer_released(path: &std::path::Path) -> SqliteJournal {
    timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(db) = SqliteJournal::open_existing(path) {
                return db;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

struct Tracked<W> {
    out: W,
    stall: Arc<Semaphore>,
}

fn tracked<W>(out: W) -> (Tracked<W>, Arc<Semaphore>) {
    let stall = Arc::new(Semaphore::new(0));
    (
        Tracked {
            out,
            stall: stall.clone(),
        },
        stall,
    )
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Tracked<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let out = Pin::new(&mut self.out).poll_write(cx, buf);
        if out.is_pending() {
            self.stall.add_permits(1);
        }
        out
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.out).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.out).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn cancel_while_response_flushes_targets_the_queued_prompt() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let script = Arc::new(ScriptedProvider::new([say("first"), say("second")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(8192);
    let paused = Arc::new(Semaphore::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let waker = Arc::new(std::sync::Mutex::<Option<std::task::Waker>>::new(None));
    let tx = FlushGate {
        out: tx,
        paused: paused.clone(),
        release: release.clone(),
        waker: waker.clone(),
        block: false,
    };
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    client.send(prompt("first", &id, "first")).await;
    started(&paused).await;
    client.send(prompt("second", &id, "second")).await;
    client.send(cancel(&id)).await;
    release.store(true, Ordering::Release);
    if let Some(w) = waker.lock().unwrap().take() {
        w.wake();
    }
    assert_eq!(
        client.reply("first").await["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(
        client.reply("second").await["result"]["stopReason"],
        "cancelled"
    );
    assert_eq!(script.requests().len(), 1);
    client.eof().await;
    joined(task).await;
}

struct FlushGate<W> {
    out: W,
    paused: Arc<Semaphore>,
    release: Arc<std::sync::atomic::AtomicBool>,
    waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
    block: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for FlushGate<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let out = Pin::new(&mut self.out).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = out
            && buf[..n]
                .windows(b"\"id\":\"first\"".len())
                .any(|b| b == b"\"id\":\"first\"")
        {
            self.block = true;
        }
        out
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        *self.waker.lock().unwrap() = Some(cx.waker().clone());
        if self.block && !self.release.load(std::sync::atomic::Ordering::Acquire) {
            self.paused.add_permits(1);
            return Poll::Pending;
        }
        Pin::new(&mut self.out).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.out).poll_shutdown(cx)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_queued_input_before_actor_admission() {
    cancel_at_admission(false).await;
}

#[tokio::test]
async fn cancel_while_append_ack_is_withheld() {
    cancel_at_admission(true).await;
}

async fn cancel_at_admission(append: bool) {
    struct Gate {
        script: Arc<ScriptedProvider>,
        reached: Arc<Semaphore>,
        release: Option<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    }
    impl ModelProvider for Gate {
        fn execution_identity(&self) -> &str {
            // Authority is prepared for the queued input before owner.admit.
            if let Some(rx) = &self.release {
                self.reached.add_permits(1);
                rx.lock().unwrap().recv_timeout(DEADLINE).unwrap();
            }
            "gate"
        }

        fn available(&self) -> bool {
            // Fresh admission has sampled its guard. On the single-thread
            // runtime the test resumes when the actor awaits the locked append.
            if self.release.is_none() {
                self.reached.add_permits(1);
            }
            true
        }

        fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
            self.script.stream(req)
        }
    }
    let (release, rx) = std::sync::mpsc::channel();
    let reached = Arc::new(Semaphore::new(0));
    let script = Arc::new(ScriptedProvider::new([say("unexpected dispatch")]));
    let gate = Gate {
        script: script.clone(),
        reached: reached.clone(),
        release: (!append).then(|| std::sync::Mutex::new(rx)),
    };
    let rt = Runtime::builder(gate, model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let mut server = std::pin::pin!(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    let (path, lock) = tokio::select! {
        res = &mut server => panic!("early exit: {res:?}"),
        state = async {
            init(&mut client).await;
            let id = new(&mut client, &dir).await;
            let path = dir.0.join(id.as_str().unwrap()).join("journal.db");
            let lock = append.then(|| {
                let db = rusqlite::Connection::open(&path).unwrap();
                db.execute_batch("BEGIN IMMEDIATE").unwrap();
                db
            });
            client.send(prompt("p", &id, "skip")).await;
            started(&reached).await;
            client.send(cancel(&id)).await;
            (path, lock)
        } => state,
    };
    // Poll the biased ACP reader through the cancel frame before releasing either gate.
    assert!(futures_util::poll!(&mut server).is_pending());
    if let Some(db) = lock {
        db.execute_batch("ROLLBACK").unwrap();
    } else {
        release.send(()).unwrap();
    }
    let (result, ()) = tokio::join!(server, async {
        assert_eq!(client.reply("p").await["result"]["stopReason"], "cancelled");
        client.eof().await;
    });
    result.unwrap();
    assert!(script.requests().is_empty());
    let head = SqliteJournal::open_existing(path).unwrap().head().unwrap();
    assert!(head.active.is_none());
    assert_eq!(head.next_turn.0, if append { 2 } else { 1 });
}

#[tokio::test]
async fn cancel_received_before_submit_leaves_no_turn() {
    use tokio::io::AsyncWriteExt;

    let script = Arc::new(ScriptedProvider::new([say("only admitted prompt")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    let batch = format!("{}\n{}\n", prompt("cancelled", &id, "skip"), cancel(&id));
    client.tx.write_all(batch.as_bytes()).await.unwrap();
    assert_eq!(
        client.reply("cancelled").await["result"]["stopReason"],
        "cancelled"
    );
    assert!(script.requests().is_empty());
    client.send(prompt("next", &id, "run")).await;
    assert_eq!(
        client.reply("next").await["result"]["stopReason"],
        "end_turn"
    );
    assert_eq!(script.requests().len(), 1);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn oversized_tool_image_succeeds_live_and_on_session_load() {
    let tool = fn_tool(spec(), |_: Value, _| async {
        Ok(ToolOutput {
            model_view: "Read image".into(),
            images: vec![ion_ai::ImageData {
                media_type: "image/png".into(),
                data_b64: "A".repeat(MAX_LINE_BYTES - 64),
            }],
            ..ToolOutput::default()
        })
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([
            response(StopReason::ToolUse, vec![call("img")]),
            say("done"),
        ]),
        model(),
    )
    .context(ion_session::ContextConfig {
        max_input_bytes: 8 * 1024 * 1024,
        reply_reserve_bytes: 64 * 1024,
        keep_recent_turns: 4,
    })
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(65536);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt.clone(), &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    client.send(prompt("p", &id, "read image")).await;
    let mut saw_omitted = false;
    loop {
        let (msg, n) = client.recv().await;
        assert!(n <= MAX_LINE_BYTES);
        if msg["id"] == "p" {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        let u = &msg["params"]["update"];
        if u["sessionUpdate"] == "tool_call_update"
            && u["status"] == "completed"
            && u["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|s| s.contains("Image omitted: exceeds ACP frame limit"))
        {
            saw_omitted = true;
        }
    }
    assert!(saw_omitted);
    client.eof().await;
    joined(task).await;

    let (mut client, rx, tx) = Client::connect(65536);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    client.send(load(&dir, id)).await;
    let mut saw_replay_omitted = false;
    loop {
        let (msg, n) = client.recv().await;
        assert!(n <= MAX_LINE_BYTES);
        if msg["id"] == "load" {
            assert_eq!(msg["result"], json!({}));
            break;
        }
        let u = &msg["params"]["update"];
        if u["sessionUpdate"] == "tool_call_update"
            && u["status"] == "completed"
            && u["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|s| s.contains("Image omitted: exceeds ACP frame limit"))
        {
            saw_replay_omitted = true;
        }
    }
    assert!(saw_replay_omitted);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn retried_model_stream_emits_only_final_committed_text() {
    use ion_ai::{StreamEvent, WireError};

    let provider = ScriptedProvider::from_events([
        vec![
            Ok(StreamEvent::TextDelta("obsolete prefix ".into())),
            Err(WireError::Transport("reset mid-stream".into())),
        ],
        vec![
            Ok(StreamEvent::TextDelta("clean final answer".into())),
            Ok(StreamEvent::Done(say("clean final answer"))),
        ],
    ]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = new(&mut client, &dir).await;
    client.send(prompt("retry", &id, "hello")).await;
    let mut seen = String::new();
    loop {
        let (msg, _) = client.recv().await;
        if msg["id"] == "retry" {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        let u = &msg["params"]["update"];
        if u["sessionUpdate"] == "agent_message_chunk" {
            seen.push_str(u["content"]["text"].as_str().unwrap());
        }
    }
    assert_eq!(seen, "clean final answer");
    client.eof().await;
    joined(task).await;
}
