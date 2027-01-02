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
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let id = create(&mut client, &dir).await;
    client.eof().await;
    joined(task).await;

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
    create(&mut client, &dir).await;
    client
        .send(req(
            "load",
            "session/load",
            json!({"sessionId":id, "cwd":dir.0}),
        ))
        .await;
    assert_eq!(client.reply("load").await["result"], json!({}));
    assert_eq!(builds.load(Ordering::Relaxed), 2);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn prompts_validate_blocks_and_forward_text_resources() {
    let script = Arc::new(ScriptedProvider::new([say("done")]));
    let dir = Dir::new();
    let rt = Runtime::builder(script.clone(), model()).build().unwrap();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let a = create(&mut client, &dir).await;

    for blocks in [
        json!([]),
        json!([{"type":"resource", "resource":{"uri":"file:///notes", "blob":"AA=="}}]),
        json!([{"type":"resource", "resource":{"uri":"file:///notes", "text":"abc", "blob":"AA=="}}]),
        json!([{"type":"resource", "resource":{"uri":"", "text":"abc"}}]),
    ] {
        client
            .send(req(
                "invalid",
                "session/prompt",
                json!({"sessionId":a,"prompt":blocks}),
            ))
            .await;
        assert_eq!(client.reply("invalid").await["error"]["code"], -32602);
    }
    assert!(script.requests().is_empty());
    client
        .send(req(
            "link",
            "session/prompt",
            json!({"sessionId":a, "prompt":[
                {"type":"text", "text":"Inspect this"},
                {"type":"resource_link", "name":"notes", "uri":"file:///workspace/notes"},
                {"type":"resource", "resource":{"uri":"file:///empty", "mimeType":"text/plain", "text":""}},
                {"type":"resource", "resource":{"uri":"file:///notes", "name":"draft", "mimeType":"text/plain", "text":"embedded notes"}},
                {"type":"resource", "name":"copy", "resource":{"uri":"file:///copy", "text":"embedded notes"}}
            ]}),
        ))
        .await;
    assert_eq!(
        client.reply("link").await["result"]["stopReason"],
        "end_turn"
    );
    let requests = script.requests();
    let parts = &requests[0].messages.last().unwrap().parts;
    assert_eq!(
        parts,
        &[
            ContentPart::Text("Inspect this".into()),
            ContentPart::Text("notes (file:///workspace/notes)".into()),
            ContentPart::Text("file:///empty\n".into()),
            ContentPart::Text("draft (file:///notes)\nembedded notes".into()),
            ContentPart::Text("copy (file:///copy)\nembedded notes".into()),
        ]
    );

    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn ninth_session_is_rejected_without_evicting_the_first_eight() {
    let script = ScriptedProvider::new((0..8).map(|_| say("done")));
    let rt = Runtime::builder(script, model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt.clone(), &dir.0), rx, tx));
    init(&mut client).await;
    let saved = create(&mut client, &dir).await;
    client.eof().await;
    joined(task).await;

    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    let mut ids = Vec::new();
    for _ in 0..8 {
        let id = create(&mut client, &dir).await;
        assert!(!ids.contains(&id), "duplicate session {id}");
        ids.push(id);
    }
    client.send(req("full", "session/new", setup(&dir))).await;
    let load = |id: &Value| req("full", "session/load", json!({"sessionId":id,"cwd":dir.0}));
    let err = client.reply("full").await["error"].clone();
    assert_eq!(err["code"], -32010);
    assert_eq!(err["message"], "ACP session capacity reached (8 sessions)");
    client.send(load(&saved)).await;
    assert_eq!(client.reply("full").await["error"], err);
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 9);
    client.send(load(&ids[0])).await;
    assert_eq!(client.reply("full").await["result"], json!({}));
    let journal = |id: &Value| dir.0.join(id.as_str().unwrap()).join("journal.db");
    for id in &ids {
        client.send(prompt("check", id, "still open")).await;
        assert_eq!(
            client.reply("check").await["result"]["stopReason"],
            "end_turn"
        );
        assert!(SqliteJournal::open_existing(journal(id)).is_err());
    }
    client.eof().await;
    joined(task).await;
    for id in ids {
        assert!(SqliteJournal::open_existing(journal(&id)).is_ok());
    }
}

#[tokio::test]
async fn image_capability_matches_the_factory_policy() {
    for enabled in [true, false] {
        let script = Arc::new(ScriptedProvider::new([say("done")]));
        let rt = Runtime::builder(script.clone(), model()).build().unwrap();
        let dir = Dir::new();
        let (mut client, rx, tx) = Client::connect(4096);
        let factory = SessionFactory::new(rt, &dir.0);
        let factory = if enabled {
            factory
        } else {
            factory.with_images(false)
        };
        let task = tokio::spawn(acp::serve(factory, rx, tx));
        client
            .send(req("init", "initialize", json!({"protocolVersion":1})))
            .await;
        let res = client.reply("init").await;
        assert_eq!(
            res["result"]["agentCapabilities"]["promptCapabilities"]["image"],
            enabled
        );
        let id = create(&mut client, &dir).await;
        if enabled {
            for (mime, data) in [
                ("image/png", "!".into()),
                ("text/plain", "AA==".into()),
                ("image/svg+xml", "AA==".into()),
                (
                    "image/png",
                    "AAAA".repeat(ion_ai::ImageData::PROMPT_BYTES / 3 + 1),
                ),
            ] {
                client.send(req("bad", "session/prompt", json!({"sessionId":id,"prompt":[{"type":"image","data":data,"mimeType":mime}]}))).await;
                assert_eq!(client.reply("bad").await["error"]["code"], -32602);
            }
            assert!(script.requests().is_empty());
        }
        client
            .send(req(
                "img",
                "session/prompt",
                json!({"sessionId":id,"prompt":[
                    {"type":"image","data":"AA==","mimeType":"image/png"}
                ]}),
            ))
            .await;
        let res = client.reply("img").await;
        if enabled {
            assert_eq!(res["result"]["stopReason"], "end_turn");
            assert!(matches!(
                &script.requests()[0].messages[0].parts[..],
                [ContentPart::Image(_)]
            ));
        } else {
            assert_eq!(res["error"]["code"], -32602);
            assert!(script.requests().is_empty());
        }
        client.eof().await;
        joined(task).await;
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
async fn disconnect_stops_active_work_before_idle_cleanup_finishes() {
    let (rt, start) = failing_cleanup();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let builds = AtomicUsize::new(0);
    let joined = Arc::new(tokio::sync::Notify::new());
    let factory = SessionFactory::with_runtime_cleanup(Some(dir.0.clone()), move |cwd, _| {
        let first = builds.fetch_add(1, Ordering::Relaxed) == 0;
        let joined = joined.clone();
        let runtime = Runtime::new((**rt.profile()).clone().with_cwd(cwd)?);
        Ok((runtime, move || async move {
            if first {
                joined.notified().await;
            } else {
                joined.notify_one();
            }
            Ok(())
        }))
    });
    let task = tokio::spawn(acp::serve(factory, rx, tx));
    init(&mut client).await;
    create(&mut client, &dir).await;
    let id = create(&mut client, &dir).await;
    client.send(prompt("p", &id, "start")).await;
    started(&start).await;
    client.eof().await;
    let err = timeout(DEADLINE, task).await.unwrap().unwrap().unwrap_err();
    assert!(
        err.to_string().contains("cleanup failed in fixture"),
        "{err}"
    );
}

#[tokio::test]
async fn cancel_returns_interrupt_cleanup_failure() {
    let (rt, start) = failing_cleanup();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let builds = AtomicUsize::new(0);
    let factory = SessionFactory::with_runtime_cleanup(Some(dir.0.clone()), move |cwd, _| {
        let n = builds.fetch_add(1, Ordering::Relaxed);
        let runtime = Runtime::new((**rt.profile()).clone().with_cwd(cwd)?);
        Ok((runtime, move || async move {
            Err(std::io::Error::other(format!("resource {n} failed to close")).into())
        }))
    });
    let task = tokio::spawn(acp::serve(factory, rx, tx));
    init(&mut client).await;
    let id = create(&mut client, &dir).await;
    create(&mut client, &dir).await;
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
    let message = err.to_string();
    assert!(message.contains("cleanup failed in fixture"), "{message}");
    for n in 0..2 {
        assert!(
            message.contains(&format!("resource {n} failed to close")),
            "{message}"
        );
    }
}

#[tokio::test]
async fn load_passes_saved_model_binding_to_runtime_factory() {
    let dir = Dir::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider_a = Arc::new(ScriptedProvider::new([say("from-a-1"), say("from-a-2")]));
    let provider_b = Arc::new(ScriptedProvider::new([say("from-b")]));
    let model_a = ion_ai::ModelRef {
        provider: ion_ai::ProviderId("alpha".into()),
        model: ion_ai::ModelId("model-a".into()),
    };
    let model_b = ion_ai::ModelRef {
        provider: ion_ai::ProviderId("beta".into()),
        model: ion_ai::ModelId("model-b".into()),
    };

    let (mut client, rx, tx) = Client::connect(4096);
    let factory_a = SessionFactory::with_runtime_cleanup(Some(dir.0.clone()), {
        let p = provider_a.clone();
        let m = model_a.clone();
        let seen = seen.clone();
        move |cwd, saved| {
            seen.lock().unwrap().push(saved.and_then(|s| s.model));
            let rt = Runtime::builder(p.clone(), m.clone())
                .cwd(cwd)
                .build()
                .unwrap();
            Ok((rt, || async { Ok(()) }))
        }
    });
    let task = tokio::spawn(acp::serve(factory_a, rx, tx));
    init(&mut client).await;
    let id = create(&mut client, &dir).await;
    client.send(prompt("p1", &id, "first")).await;
    let reply = client.reply("p1").await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    client.eof().await;
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();

    let (mut client, rx, tx) = Client::connect(4096);
    let factory_b = SessionFactory::with_runtime_cleanup(Some(dir.0.clone()), {
        let pa = provider_a.clone();
        let pb = provider_b.clone();
        let ma = model_a.clone();
        let mb = model_b.clone();
        let seen = seen.clone();
        move |cwd, saved| {
            let saved = saved.and_then(|s| s.model);
            seen.lock().unwrap().push(saved.clone());
            let (p, m) = if saved.as_ref() == Some(&ma) {
                (pa.clone(), ma.clone())
            } else {
                (pb.clone(), mb.clone())
            };
            let rt = Runtime::builder(p, m).cwd(cwd).build().unwrap();
            Ok((rt, || async { Ok(()) }))
        }
    });
    let task = tokio::spawn(acp::serve(factory_b, rx, tx));
    init(&mut client).await;
    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": "load",
            "method": "session/load",
            "params": {"sessionId": id, "cwd": dir.0, "mcpServers": []}
        }))
        .await;
    assert!(client.reply("load").await.get("error").is_none());
    client.send(prompt("p2", &id, "second")).await;
    let reply = client.reply("p2").await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    client.eof().await;
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();

    assert_eq!(*seen.lock().unwrap(), vec![None, Some(model_a)]);
    assert_eq!(provider_a.requests().len(), 2);
    assert_eq!(provider_b.requests().len(), 0);
}
