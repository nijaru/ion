use super::*;

async fn create(client: &mut Client, dir: &Dir) -> Value {
    client.send(req("new", "session/new", setup(dir))).await;
    let msg = client.reply("new").await;
    assert!(msg["result"]["sessionId"].is_string(), "{msg}");
    msg["result"]["sessionId"].clone()
}

#[tokio::test]
async fn initialize_reply_flushes_after_immediate_eof() {
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    client
        .send(req("init", "initialize", json!({"protocolVersion":1})))
        .await;
    client.eof().await;
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    assert_eq!(client.reply("init").await["result"]["protocolVersion"], 1);
    joined(task).await;
}

#[tokio::test]
async fn runtime_construction_is_off_worker_for_new_and_load() {
    let dir = Dir::new();
    let worker = std::thread::current().id();
    let cwd = dir.0.canonicalize().unwrap();
    let builds = Arc::new(AtomicUsize::new(0));
    let factory = SessionFactory::with_runtime(Some(dir.0.clone()), {
        let builds = builds.clone();
        move |path| {
            assert_ne!(std::thread::current().id(), worker);
            assert_eq!(path, cwd);
            builds.fetch_add(1, Ordering::Relaxed);
            Ok(Runtime::builder(ScriptedProvider::default(), model())
                .cwd(path)
                .build()
                .unwrap())
        }
    });
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(factory, rx, tx));
    init(&mut client).await;
    let id = create(&mut client, &dir).await;
    for _ in 0..8 {
        create(&mut client, &dir).await;
    }
    client
        .send(req(
            "load",
            "session/load",
            json!({"sessionId":id, "cwd":dir.0}),
        ))
        .await;
    assert_eq!(client.reply("load").await["result"], json!({}));
    assert_eq!(builds.load(Ordering::Relaxed), 10);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn sessions_survive_new_bindings_until_evicted_and_links_reach_the_model() {
    let script = Arc::new(ScriptedProvider::new([say("done"), say("done")]));
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let a = create(&mut client, &dir).await;
    let b = create(&mut client, &dir).await;

    client
        .send(req(
            "link",
            "session/prompt",
            json!({"sessionId":a, "prompt":[
                {"type":"text", "text":"Inspect this"},
                {"type":"resource_link", "name":"notes", "uri":"file:///workspace/notes"}
            ]}),
        ))
        .await;
    assert_eq!(
        client.reply("link").await["result"]["stopReason"],
        "end_turn"
    );
    let requests = script.requests();
    assert!(requests[0].messages.iter().any(|msg| msg.parts.iter().any(
        |p| matches!(p, ContentPart::Text(s) if s.contains("notes (file:///workspace/notes)"))
    )));

    let mut ids = vec![a.clone(), b.clone()];
    for _ in 0..7 {
        ids.push(create(&mut client, &dir).await);
    }
    let journal = |id: &Value| dir.0.join(id.as_str().unwrap()).join("journal.db");
    assert!(SqliteJournal::open_existing(journal(&a)).is_ok());
    client.send(prompt("evicted", &a, "retry")).await;
    assert_eq!(client.reply("evicted").await["error"]["code"], -32602);
    client.send(prompt("b", &b, "still open")).await;
    assert_eq!(client.reply("b").await["result"]["stopReason"], "end_turn");
    for id in &ids[1..] {
        assert!(SqliteJournal::open_existing(journal(id)).is_err());
    }
    client.eof().await;
    joined(task).await;
    for id in ids {
        assert!(SqliteJournal::open_existing(journal(&id)).is_ok());
    }
}

#[tokio::test]
async fn large_text_is_chunked_live_and_after_reopening_for_load() {
    let text = "🌊\u{1}".repeat(1024 * 1024);
    let rt = Runtime::builder(ScriptedProvider::new([say(&text)]), model())
        .build()
        .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(65536);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt.clone(), &dir.0), rx, tx));
    init(&mut client).await;
    let id = create(&mut client, &dir).await;
    client.send(prompt("large", &id, "work")).await;
    assert_eq!(
        collect(&mut client, "large", &text).await["stopReason"],
        "end_turn"
    );
    client.eof().await;
    joined(task).await;

    let (mut client, rx, tx) = Client::connect(65536);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    client
        .send(req(
            "load",
            "session/load",
            json!({"sessionId":id, "cwd":dir.0}),
        ))
        .await;
    assert_eq!(collect(&mut client, "load", &text).await, json!({}));
    client.eof().await;
    joined(task).await;
}

async fn collect(client: &mut Client, id: &str, text: &str) -> Value {
    let mut seen = String::new();
    let mut chunks = 0;
    loop {
        let (msg, n) = client.recv().await;
        assert!(n <= MAX_LINE_BYTES);
        if msg["id"] == id {
            assert_eq!(seen, text);
            assert!(chunks >= 5);
            return msg["result"].clone();
        }
        let update = &msg["params"]["update"];
        if update["sessionUpdate"] == "agent_message_chunk" {
            let part = update["content"]["text"].as_str().unwrap();
            assert!(!part.is_empty() && part.len() <= 1024 * 1024);
            seen.push_str(part);
            chunks += 1;
        }
    }
}

#[tokio::test]
async fn cancel_returns_interrupt_cleanup_failure() {
    let start = Arc::new(Semaphore::new(0));
    let tool = fn_tool(spec(), {
        let start = start.clone();
        move |_: Value, ctx| {
            let start = start.clone();
            async move {
                start.add_permits(1);
                ctx.cancel.cancelled().await;
                Err(ToolError::Cleanup("cleanup failed in fixture".into()))
            }
        }
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([response(StopReason::ToolUse, vec![call("cancel")])]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = create(&mut client, &dir).await;
    client.send(prompt("p", &id, "start")).await;
    started(&start).await;
    client
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}))
        .await;
    let msg = client.reply("p").await;
    assert_eq!(msg["error"]["code"], -32603, "{msg}");
    assert!(
        msg["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cleanup failed in fixture")
    );
    client.eof().await;
    let err = timeout(DEADLINE, task).await.unwrap().unwrap().unwrap_err();
    assert!(err.to_string().contains("cleanup failed in fixture"));
}
