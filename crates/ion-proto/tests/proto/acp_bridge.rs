use super::*;
use ion_harness::{Access, ToolSelection, select_tools};
use tokio::{io::AsyncReadExt, net::TcpStream};

struct Endpoint {
    addr: String,
    auth: String,
}

impl Endpoint {
    async fn receive(peers: &mut Peers, method: &str) -> (Client, Value, Self) {
        let mut peer = timeout(DEADLINE, peers.0.recv()).await.unwrap().unwrap();
        let init = request(&mut peer, "initialize").await;
        reply(&mut peer,&init["id"],json!({"protocolVersion":1,"agentCapabilities":{"loadSession":true,"mcpCapabilities":{"http":true}}})).await;
        let req = request(&mut peer, method).await;
        let servers = req["params"]["mcpServers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        let server = &servers[0];
        assert_eq!(server["type"], "http");
        assert_eq!(server["name"], "ion");
        assert_eq!(server["headers"][0]["name"], "Authorization");
        let auth = server["headers"][0]["value"].as_str().unwrap().to_owned();
        assert_eq!(auth.strip_prefix("Bearer ").unwrap().len(), 64);
        let addr = server["url"]
            .as_str()
            .unwrap()
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/mcp")
            .unwrap()
            .to_owned();
        assert!(addr.starts_with("127.0.0.1:"));
        (peer, req, Self { addr, auth })
    }

    async fn raw(&self, request: &str) -> String {
        timeout(DEADLINE, async {
            let mut socket = TcpStream::connect(&self.addr).await.unwrap();
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut result = String::new();
            socket.read_to_string(&mut result).await.unwrap();
            result
        })
        .await
        .unwrap()
    }

    async fn post(&self, body: Value) -> (u16, Value) {
        let body = body.to_string();
        let response = self.raw(&format!("POST /mcp HTTP/1.1\r\nHost: {}\r\nOrigin: http://[::1]:8080\r\nauthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", self.addr, self.auth, body.len())).await;
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (
            status,
            if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(body).unwrap()
            },
        )
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let (status, body) = self
            .post(json!({"jsonrpc":"2.0","id":"id","method":method,"params":params}))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["id"], "id");
        body
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        self.rpc("tools/call", json!({"name":name,"arguments":args}))
            .await
    }

    // A new connection after shutdown can reach a different listener that
    // reused the port. Follow an incomplete request on this bridge instead.
    async fn pending_request(&self) -> TcpStream {
        timeout(DEADLINE, async {
            let mut socket = TcpStream::connect(&self.addr).await.unwrap();
            socket.write_all(b"POST /mcp HTTP/1.1\r\n").await.unwrap();
            socket
        })
        .await
        .unwrap()
    }
}

async fn assert_closed(mut socket: TcpStream) {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
    match timeout(DEADLINE, socket.read(&mut [0])).await.unwrap() {
        Ok(0) => (),
        Err(err) if matches!(err.kind(), ConnectionAborted | ConnectionReset) => (),
        result => panic!("expected bridge shutdown, got {result:?}"),
    }
}

fn builder(dir: &Dir) -> (RuntimeBuilder, Peers) {
    let (backend, peers) = connector("bridge");
    let backend = ExecutionBackend::Agent(Arc::new(backend.with_tool_bridge()));
    (
        RuntimeBuilder::new(backend, route("one")).cwd(dir.0.clone()),
        peers,
    )
}

#[tokio::test]
async fn authenticated_discovery_and_turn_gating() {
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let rt = builder.tools(ion_harness::tools()).build().unwrap();
    let session = rt.open_memory().await.unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
    let auth = format!("Authorization: {}\r\n", endpoint.auth);
    for (line, headers, status) in [
        ("POST /mcp", String::new(), 401),
        ("POST /mcp", "Authorization: Bearer wrong\r\n".into(), 401),
        ("POST /mcp", format!("{auth}{auth}"), 401),
        (
            "POST /mcp",
            format!("{auth}Origin: https://localhost.example.org\r\n"),
            403,
        ),
        (
            "POST /mcp",
            format!("{auth}Origin: http://localhost:80@evil.com\r\n"),
            403,
        ),
        ("POST /other", auth.clone(), 404),
        ("GET /mcp", auth.clone(), 405),
        (
            "POST /mcp",
            format!("{auth}Content-Length: 2097153\r\n"),
            413,
        ),
        (
            "POST /mcp",
            format!("{auth}Content-Length: 1\r\nContent-Length: 1\r\n"),
            400,
        ),
        (
            "POST /mcp",
            format!("{auth}Transfer-Encoding: chunked\r\n"),
            400,
        ),
        (
            "POST /mcp",
            format!("{auth}X: {}\r\n", "a".repeat(16384)),
            431,
        ),
    ] {
        let res = endpoint
            .raw(&format!("{line} HTTP/1.1\r\n{headers}\r\n"))
            .await;
        assert!(res.starts_with(&format!("HTTP/1.1 {status} ")), "{res}");
        assert!(!res.contains(&endpoint.auth[7..]));
    }
    for (version, expected) in [("2025-06-18", "2025-06-18"), ("future", "2025-03-26")] {
        let init = endpoint
            .rpc("initialize", json!({"protocolVersion":version}))
            .await;
        assert_eq!(
            init["result"],
            json!({"protocolVersion":expected,"capabilities":{"tools":{}},"serverInfo":{"name":"ion","version":env!("CARGO_PKG_VERSION")}})
        );
    }
    assert_eq!(
        endpoint
            .post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await,
        (202, Value::Null)
    );
    assert_eq!(endpoint.rpc("ping", json!({})).await["result"], json!({}));
    assert_eq!(
        endpoint.rpc("unknown", json!({})).await["error"]["code"],
        -32601
    );
    let list = endpoint.rpc("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let read = rt.profile().tools.spec("read").unwrap();
    assert!(tools.contains(
        &json!({"name":"read","inputSchema":read.schema,"description":read.description})
    ));
    assert!(!tools.iter().any(|t| t["name"] == "codemode"));
    let args = json!({"path":"x","content":"no"});
    assert_eq!(
        endpoint.call("write", args.clone()).await["error"]["code"],
        -32000
    );
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    assert_eq!(
        endpoint.call("write", json!({})).await["result"]["isError"],
        true
    );
    assert_eq!(
        endpoint.call("subagent", json!({})).await["error"]["code"],
        -32602
    );
    answer(&mut peer, &prompt, "ok").await;
    assert_eq!(wait(&run).await.text, "ok");
    assert_eq!(endpoint.call("write", args).await["error"]["code"], -32000);
    assert!(!dir.0.join("x").exists());
    let pending = endpoint.pending_request().await;
    let report = session.close().await.unwrap();
    assert!(report.cleanup_errors.is_empty(), "{report:?}");
    assert_closed(pending).await;
}

#[tokio::test]
async fn workspace_authority_and_publication_survive_peer_echoes_and_replay() {
    for access in [Access::ReadOnly, Access::WorkspaceWrite, Access::FullAccess] {
        if access == Access::WorkspaceWrite && !cfg!(any(target_os = "linux", target_os = "macos"))
        {
            continue;
        }
        let dir = Dir::new();
        let cwd = Dir::new();
        let (builder, mut peers) = builder(&cwd);
        let tools = select_tools(
            Default::default(),
            ToolSelection {
                access,
                ..Default::default()
            },
            vec![],
        )
        .unwrap();
        let mut policy = ion_agent::Policy::default();
        if let Some(permissions) = access.sandbox().unwrap() {
            policy.permissions = permissions;
        }
        let rt = builder.policy(policy).tools(tools).build().unwrap();
        let db = dir.0.join("history.db");
        let session = rt.open_new(&db).await.unwrap();
        let run = session.submit(user("change")).await.unwrap();
        let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
        reply(&mut peer, &req["id"], options("one", "low")).await;
        let prompt = request(&mut peer, "session/prompt").await;
        update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"peer-only","kind":"edit","title":"peer edit","rawInput":{"path":"y"},"status":"completed"})).await;
        let write = endpoint
            .call("write", json!({"path":"x","content":"before"}))
            .await;
        if access == Access::ReadOnly {
            assert_eq!(write["error"]["code"], -32602);
            assert!(!cwd.0.join("x").exists());
            let tools = endpoint.rpc("tools/list", json!({})).await;
            assert!(
                !tools["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["name"] == "write")
            );
        } else {
            assert_eq!(write["result"]["isError"], false, "{write}");
            let args = json!({"path":"x","edits":[{"old_text":"before","new_text":"after"}]});
            update(&mut peer,json!({"sessionUpdate":"tool_call","toolCallId":"unrelated-id","kind":"edit","title":"ion edit","rawInput":args})).await;
            let edit = endpoint.call("edit", args.clone()).await;
            assert_eq!(edit["result"]["isError"], false, "{edit}");
            update(&mut peer,json!({"sessionUpdate":"tool_call_update","toolCallId":"unrelated-id","status":"completed","rawOutput":"untrusted"})).await;
            assert_eq!(std::fs::read_to_string(cwd.0.join("x")).unwrap(), "after");
            let read = endpoint.call("read", json!({"path":"x"})).await;
            assert!(
                read["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("after")
            );
            assert_eq!(endpoint.call("edit", args).await["result"]["isError"], true);
            let outside = dir.0.join("outside");
            let out = endpoint
                .call("write", json!({"path":outside,"content":"test"}))
                .await;
            assert_eq!(out["result"]["isError"], access == Access::WorkspaceWrite);
            assert_eq!(outside.exists(), access == Access::FullAccess);
        }
        answer(&mut peer, &prompt, "ok").await;
        assert_eq!(wait(&run).await.text, "ok");
        let pending = endpoint.pending_request().await;
        session.close().await.unwrap();
        assert_closed(pending).await;
        let session = rt.open_existing(&db).await.unwrap();
        let mut replay = session.replay(Seq(0)).await.unwrap();
        let mut transcript = Transcript::new();
        let mut edits = 0;
        let mut reports = 0;
        while let Some(rec) = replay.next().await.unwrap() {
            assert!(transcript.apply(&rec));
            if let Entry::AgentProgress {
                update:
                    AgentUpdate::Tool {
                        tool,
                        facts,
                        output,
                        status: Some(ToolStatus::Ok),
                        ..
                    },
                ..
            } = &rec.entry
            {
                if tool == "acp:edit" {
                    reports += 1;
                    assert_eq!(facts.as_deref(), Some(&ToolFacts::Change(vec!["y".into()])));
                }
                if tool == "edit" {
                    edits += 1;
                    assert_eq!(facts.as_deref(), Some(&ToolFacts::Change(vec!["x".into()])));
                    assert!(output.contains("+after"), "{output}");
                }
            }
        }
        assert_eq!(reports, 1);
        assert_eq!(edits, usize::from(access != Access::ReadOnly));
        let paths: Vec<_> = transcript
            .items()
            .iter()
            .filter_map(|item| transcript.change_paths(item.id))
            .flatten()
            .collect();
        assert!(!paths.iter().any(|p| p.as_str() == "y"));
        assert_eq!(
            paths.iter().filter(|p| p.as_str() == "x").count(),
            edits * 2
        );
        let run = session.submit(user("again")).await.unwrap();
        let (mut peer, req, new) = Endpoint::receive(&mut peers, "session/load").await;
        assert_ne!(endpoint.auth, new.auth);
        assert_eq!(
            new.call("read", json!({"path":"x"})).await["error"]["code"],
            -32000
        );
        reply(&mut peer, &req["id"], options("one", "low")).await;
        let prompt = request(&mut peer, "session/prompt").await;
        answer(&mut peer, &prompt, "ok").await;
        wait(&run).await;
        let pending = new.pending_request().await;
        session.close().await.unwrap();
        assert_closed(pending).await;
    }
}

#[tokio::test]
async fn echoes_match_one_local_call_by_tool_arguments_and_outcome() {
    let dir = Dir::new();
    std::fs::write(dir.0.join("x"), "before").unwrap();
    let (builder, mut peers) = builder(&dir);
    let session = builder
        .tools(ion_harness::tools())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    let args = json!({"path":"x","edits":[{"old_text":"before","new_text":"after"}]});
    let (a, b) = tokio::join!(
        endpoint.call("edit", args.clone()),
        endpoint.call("edit", args.clone())
    );
    assert_ne!(a["result"]["isError"], b["result"]["isError"]);
    for (id, name, status) in [
        ("a", "mcp__ion__edit", "completed"),
        ("b", "ion/edit", "failed"),
    ] {
        let input = if id == "a" {
            json!({"name":name,"arguments":args})
        } else {
            args.clone()
        };
        update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":id,"title":name,"kind":"other","rawInput":input})).await;
        update(
            &mut peer,
            json!({"sessionUpdate":"tool_call_update","toolCallId":id,"title":"done","status":status}),
        )
        .await;
    }
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"extra","title":"independent edit","kind":"edit","rawInput":args,"status":"completed"})).await;
    std::fs::write(dir.0.join("y"), "other").unwrap();
    let read = endpoint.call("read", json!({"path":"y"})).await;
    assert_eq!(read["result"]["isError"], false);
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"foreign","title":"reader","kind":"read","rawInput":{"name":"mcp__other__read","arguments":{"path":"y"}},"status":"completed"})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"foreign_title","title":"mcp__other__read","kind":"read","rawInput":{"path":"y"},"status":"completed"})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"different","title":"peer edit","kind":"edit","rawInput":{"path":"y"},"status":"completed"})).await;
    for (id, title, input) in [
        (
            "sticky_name",
            "reader",
            json!({"name":"other/read","arguments":{"path":"y"}}),
        ),
        ("sticky_server", "reader", json!({"serverName":"other"})),
        ("sticky_title", "other/read", json!({"path":"y"})),
    ] {
        update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":id,"title":title,"kind":"read","rawInput":input})).await;
        update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":id,"title":"ion/read","rawInput":{"path":"y"},"status":"completed"})).await;
    }
    // Generic MCP titles identify the operation, not the server. Require the
    // full arguments and a matching terminal result, even across split updates.
    let args = json!({"path":"y","offset":1});
    assert_eq!(
        endpoint.call("read", args.clone()).await["result"]["isError"],
        false
    );
    for (id, input, status) in [
        ("short", json!({"path":"y","offset":2}), "completed"),
        (
            "foreign_mcp",
            json!({"name":"mcp__other__read","arguments":args}),
            "completed",
        ),
        (
            "other_server",
            json!({"serverName":"other","arguments":args}),
            "completed",
        ),
        ("failed", args.clone(), "failed"),
        ("echo", args.clone(), "completed"),
        ("repeat", args.clone(), "completed"),
    ] {
        update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"MCP Tool read","kind":"execute","rawInput":input})).await;
        update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":id,"title":"done","status":status})).await;
    }
    // Duplicate terminal update for the same toolCallId must not create a second occurrence.
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"different","title":"peer edit","kind":"edit","rawInput":{"path":"y"},"status":"completed"})).await;
    // Split kind + rawInput across updates must still produce ToolFacts::Change.
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"split_edit","title":"Editing","kind":"edit"})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"split_edit","rawInput":{"path":"src/lib.rs"},"status":"completed"})).await;
    answer(&mut peer, &prompt, "ok").await;
    wait(&run).await;
    let mut replay = session.replay(Seq(0)).await.unwrap();
    let mut edits = Vec::new();
    let mut reports = Vec::new();
    let mut split_facts = None;
    while let Some(rec) = replay.next().await.unwrap() {
        if let Entry::AgentProgress {
            update:
                AgentUpdate::Tool {
                    id,
                    tool,
                    occ,
                    facts,
                    status: Some(status),
                    ..
                },
            ..
        } = rec.entry
        {
            match tool.as_str() {
                "edit" => edits.push((occ.unwrap(), status)),
                "read" => (),
                _ => {
                    if id == "split_edit" {
                        split_facts = facts;
                    }
                    reports.push(id);
                }
            }
        }
    }
    assert_eq!(edits.len(), 2);
    assert_ne!(edits[0].0, edits[1].0);
    assert_eq!(
        (edits[0].1, edits[1].1),
        (ToolStatus::Ok, ToolStatus::Error)
    );
    assert_eq!(
        reports,
        [
            "extra",
            "foreign",
            "foreign_title",
            "different",
            "sticky_name",
            "sticky_server",
            "sticky_title",
            "short",
            "foreign_mcp",
            "other_server",
            "failed",
            "repeat",
            "split_edit"
        ]
    );
    assert_eq!(
        split_facts,
        Some(Box::new(ion_session::ToolFacts::Change(vec![
            "src/lib.rs".into()
        ])))
    );
    let excerpt = session.handoff_excerpt().await.unwrap().unwrap();
    assert!(excerpt.contains("Ion tool edit (Ok)"), "{excerpt}");
    assert!(excerpt.contains("Peer reported acp:edit"), "{excerpt}");
    session.close().await.unwrap();
}

#[tokio::test]
async fn report_limit_cannot_be_mistaken_for_a_complete_turn() {
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let session = builder.build().unwrap().open_memory().await.unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, _) = Endpoint::receive(&mut peers, "session/new").await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    for id in ["first", "second", "third"] {
        update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"peer tool","kind":"other","rawOutput":"x".repeat(3 * 1024 * 1024),"status":"completed"})).await;
    }
    request(&mut peer, "session/cancel").await;
    answer(&mut peer, &prompt, "done").await;
    let outcome = wait(&run).await.outcome;
    assert!(
        matches!(&outcome, TurnOutcome::Failed(msg) if msg.contains("observation limit")),
        "{outcome:?}"
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn failed_publication_and_conflicting_peer_report_stay_distinct() {
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let tool = fn_tool(
        ToolSpec {
            name: "edit".into(),
            ..spec()
        },
        |_: Value, _| async {
            Ok(ion_agent::ToolOutput {
                outcome: ion_agent::ToolOutcome::Failure,
                model_view: "Stopped after first file".into(),
                evidence: ion_session::ToolEvidence::publication(vec!["x".into()]),
                ..Default::default()
            })
        },
    )
    .with_facts(|_| ToolFacts::Change(vec!["x".into(), "y".into()]));
    let session = builder
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    let args = json!({"path":"y"});
    let res = endpoint.call("edit", args.clone()).await;
    assert_eq!(res["result"]["isError"], true);
    update(&mut peer, json!({"sessionUpdate":"tool_call","toolCallId":"independent","kind":"edit","title":"edit","rawInput":args})).await;
    update(&mut peer, json!({"sessionUpdate":"tool_call_update","toolCallId":"independent","title":"done","status":"completed"})).await;
    answer(&mut peer, &prompt, "ok").await;
    wait(&run).await;
    let mut transcript = Transcript::new();
    let mut replay = session.replay(Seq(0)).await.unwrap();
    while let Some(rec) = replay.next().await.unwrap() {
        assert!(transcript.apply(&rec));
    }
    let rows: Vec<_> = transcript
        .items()
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Tool {
                tool,
                target,
                status,
                ..
            } => Some((
                tool.as_str(),
                target.as_deref(),
                *status,
                transcript.change_paths(item.id),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        (
            "edit",
            Some("2 files: x, y"),
            ToolStatus::Error,
            Some(&["x".to_owned()][..])
        )
    );
    assert_eq!(rows[1], ("acp:edit", Some("y"), ToolStatus::Ok, None));
    session.close().await.unwrap();
}

#[tokio::test]
async fn image_read_returns_and_replays_the_attachment() {
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let image = ion_ai::ImageData {
        media_type: "image/png".into(),
        data_b64: "YWJj".repeat(16_384),
    };
    let tool = fn_tool(
        ToolSpec {
            name: "read".into(),
            ..spec()
        },
        {
            let image = image.clone();
            move |_: Value, _| {
                let image = image.clone();
                async move {
                    Ok(ion_agent::ToolOutput {
                        model_view: "Read image".into(),
                        images: vec![image],
                        ..Default::default()
                    })
                }
            }
        },
    );
    let session = builder
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    let result = endpoint.call("read", json!({"path":"picture.png"})).await;
    assert_eq!(result["result"]["isError"], false);
    let block = &result["result"]["content"][1];
    assert_eq!(block["type"], "image");
    assert_eq!(block["mimeType"], image.media_type);
    assert!(block["data"] == image.data_b64);
    answer(&mut peer, &prompt, "ok").await;
    wait(&run).await;
    let mut replay = session.replay(Seq(0)).await.unwrap();
    let mut transcript = Transcript::new();
    while let Some(rec) = replay.next().await.unwrap() {
        assert!(transcript.apply(&rec));
    }
    assert!(transcript.items().iter().any(|item| matches!(&item.kind, ItemKind::Tool { images,.. } if images.as_slice() == [ion_session::transcript::ImageInfo::from(&image)])));
    session.close().await.unwrap();
}

#[tokio::test]
async fn bridge_does_not_bypass_tool_review() {
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let session = builder
        .tools(ion_harness::tools())
        .hooks(ion_agent::HookPipeline::new(vec![Arc::new(
            ion_harness::ReviewBash,
        )]))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    let out = endpoint
        .call("bash", json!({"command":"echo hi > unapproved"}))
        .await;
    assert_eq!(out["result"]["isError"], true, "{out}");
    assert!(!dir.0.join("unapproved").exists());
    answer(&mut peer, &prompt, "ok").await;
    wait(&run).await;
    session.close().await.unwrap();
}

#[derive(Clone, Copy)]
enum End {
    Stop,
    Wire,
    Shutdown,
}

#[tokio::test]
async fn settlement_cancels_inflight_effect_and_waits_for_cleanup() {
    for end in [End::Stop, End::Wire, End::Shutdown] {
        timeout(DEADLINE, settle_inflight(end)).await.unwrap();
    }
}

async fn settle_inflight(end: End) {
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let started = CancellationToken::new();
    let stopped = CancellationToken::new();
    let release = CancellationToken::new();
    let tool = fn_tool(
        ToolSpec {
            name: "read".into(),
            ..spec()
        },
        {
            let (started, stopped, release) = (started.clone(), stopped.clone(), release.clone());
            move |_: Value, ctx| {
                let (started, stopped, release) =
                    (started.clone(), stopped.clone(), release.clone());
                async move {
                    started.cancel();
                    ctx.cancel.cancelled().await;
                    stopped.cancel();
                    release.cancelled().await;
                    Err(ToolError::Cancelled)
                }
            }
        },
    );
    let session = builder
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
    reply(&mut peer, &req["id"], options("one", "low")).await;
    let prompt = request(&mut peer, "session/prompt").await;
    let pending = endpoint.pending_request().await;
    let call = endpoint.call("read", json!({}));
    let cancel = async {
        started.cancelled().await;
        match end {
            End::Wire => answer(&mut peer, &prompt, "ok").await,
            End::Stop => assert!(run.request_stop().await.unwrap()),
            End::Shutdown => session.request_close(ion_agent::CloseMode::StopAndJoin),
        }
        if !matches!(end, End::Wire) {
            request(&mut peer, "session/cancel").await;
            reply(&mut peer, &prompt["id"], json!({"stopReason":"cancelled"})).await;
        }
        stopped.cancelled().await;
        assert_eq!(
            endpoint.call("read", json!({})).await["error"]["code"],
            -32000
        );
        if !matches!(end, End::Shutdown) {
            assert_eq!(session.status().await.unwrap().1, Some(run.turn()));
        }
        release.cancel();
    };
    // Closing the peer can close the HTTP socket as soon as custody settles.
    if matches!(end, End::Shutdown) {
        tokio::select! {
            () = cancel => (),
            _ = call => panic!("tool replied before cleanup"),
        }
    } else {
        let (res, ()) = tokio::join!(call, cancel);
        assert_eq!(res["result"]["isError"], true);
    }
    let expected = if matches!(end, End::Wire) {
        TurnOutcome::Completed
    } else {
        TurnOutcome::Stopped
    };
    assert_eq!(wait(&run).await.outcome, expected);
    session.close().await.unwrap();
    assert_closed(pending).await;
}

#[tokio::test]
async fn setup_failure_and_cancellation_close_pending_bridge_requests() {
    for stop in [true, false] {
        let dir = Dir::new();
        let (builder, mut peers) = builder(&dir);
        let session = builder.build().unwrap().open_memory().await.unwrap();
        let run = session.submit(user("go")).await.unwrap();
        let (mut peer, req, endpoint) = Endpoint::receive(&mut peers, "session/new").await;
        let pending = endpoint.pending_request().await;
        if stop {
            assert!(run.request_stop().await.unwrap());
        } else {
            reply(&mut peer, &req["id"], json!({})).await;
        }
        assert_ne!(wait(&run).await.outcome, TurnOutcome::Completed);
        assert_closed(pending).await;
        session.close().await.unwrap();
    }
    let dir = Dir::new();
    let (builder, mut peers) = builder(&dir);
    let session = builder.build().unwrap().open_memory().await.unwrap();
    let run = session.submit(user("go")).await.unwrap();
    let _peer = peers.initialize(true).await;
    let TurnOutcome::Failed(msg) = wait(&run).await.outcome else {
        panic!()
    };
    assert!(msg.contains("mcpCapabilities.http"), "{msg}");
    session.close().await.unwrap();
}
