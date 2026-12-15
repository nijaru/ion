use super::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const BEARER: &str = "fixture-bearer-token";
const API_KEY: &str = "fixture-api-key";
const QUERY: &str = "fixture-query-value";
const ACK: &[u8] = b"HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";

async fn incoming(stream: TcpStream) -> (TcpStream, String, Value) {
    let mut stream = BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let head = head.to_ascii_lowercase();
    assert!(
        head.lines()
            .next()
            .unwrap()
            .ends_with(&format!(" /mcp?custom={QUERY} http/1.1"))
    );
    assert!(head.contains(&format!("authorization: bearer {BEARER}")));
    assert!(head.contains(&format!("x-api-key: {API_KEY}")));
    if head.starts_with("delete ") {
        return (stream.into_inner(), head, Value::Null);
    }
    assert!(head.starts_with("post "));
    assert!(head.contains("accept: application/json, text/event-stream"));
    let n = head
        .lines()
        .find_map(|s| s.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; n];
    stream.read_exact(&mut body).await.unwrap();
    let msg = serde_json::from_slice(&body).unwrap();
    (stream.into_inner(), head, msg)
}

async fn delete(listener: &TcpListener) {
    let (stream, _) = listener.accept().await.unwrap();
    let (mut stream, head, msg) = incoming(stream).await;
    assert!(head.starts_with("delete "));
    assert!(head.contains("mcp-session-id: fixture-session"));
    assert!(head.contains("mcp-protocol-version: 2025-03-26"));
    assert!(msg.is_null());
    stream.write_all(ACK).await.unwrap();
}

async fn respond(stream: &mut TcpStream, extra: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nconnection: close\r\n{extra}content-length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    for chunk in body.as_bytes().chunks(11) {
        stream.write_all(chunk).await.unwrap();
    }
}

const JSON: &str = "content-type: application/json\r\n";
const INIT: &str = "content-type: application/json\r\nmcp-session-id: fixture-session\r\n";

fn listener_manager(listener: &TcpListener) -> Arc<McpManager> {
    let port = listener.local_addr().unwrap().port();
    manager(json!({
        "transport":"http","url":format!("http://localhost:{port}/mcp?custom={QUERY}"),
        "headers":{"Authorization":format!("Bearer {BEARER}"),"X-Api-Key":API_KEY}
    }))
}

async fn listen() -> Option<TcpListener> {
    match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => Some(listener),
        Err(err)
            if err.kind() == std::io::ErrorKind::PermissionDenied
                && std::env::var_os("CI").is_none() =>
        {
            eprintln!("skipping MCP HTTP loopback, could not bind: {err}");
            None
        }
        Err(err) => panic!("could not bind MCP HTTP loopback: {err}"),
    }
}

async fn http_mock(listener: TcpListener) {
    let methods = [
        "initialize",
        "notifications/initialized",
        "tools/list",
        "tools/list",
        "pong",
        "tools/call",
        "tools/call",
    ];
    for (i, method) in methods.into_iter().enumerate() {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, head, msg) = incoming(stream).await;
        assert_eq!(msg["jsonrpc"], "2.0");
        if method == "pong" {
            assert_eq!(
                msg,
                json!({"jsonrpc":"2.0","id":"server-http-ping","result":{}})
            );
        } else {
            assert_eq!(msg["method"], method);
        }
        assert_eq!(head.contains("mcp-session-id: fixture-session"), i != 0);
        assert_eq!(head.contains("mcp-protocol-version: 2025-03-26"), i != 0);
        if i == 1 || method == "pong" {
            if i == 1 {
                assert!(msg.get("id").is_none());
            }
            stream.write_all(ACK).await.unwrap();
            continue;
        }
        let mut extra = JSON;
        let mut reply = json!({"jsonrpc":"2.0", "id":msg["id"]});
        let mut body = String::new();
        match i {
            0 => {
                assert_eq!(msg["params"]["protocolVersion"], "2025-03-26");
                extra = INIT;
                reply["result"] = json!({"protocolVersion":"2025-03-26", "capabilities":{"tools":{}},
                    "serverInfo":{"name":"http-test","version":"1"}});
            }
            2 => reply["result"] = json!({"tools":[], "nextCursor":"page-2"}),
            3 => {
                assert_eq!(msg["params"]["cursor"], "page-2");
                extra = "content-type: text/event-stream; charset=utf-8\r\n";
                reply["result"] = json!({"tools":[{"name":"echo","description":"Repeat Text","inputSchema":{"type":"object"}}]});
                let notice = json!({"jsonrpc":"2.0","id":"server-http-ping","method":"ping"});
                body = format!(": keepalive\r\ndata: {notice}\r\n\r\ndata: {reply}\r\n\r\n");
            }
            5 => {
                assert_eq!(msg["params"]["name"], "echo");
                let text = format!("{BEARER} {API_KEY} {QUERY}");
                extra = "content-type: text/event-stream\r\n";
                // Only the canonical decimal echo belongs to our numeric request.
                let other =
                    json!({"jsonrpc":"2.0","id":format!("0{}", msg["id"]),"result":{"content":[]}});
                reply["id"] = json!(msg["id"].to_string());
                reply["result"] = json!({"isError":true,"content":[{"type":"text","text":text}]});
                body = format!("data: {other}\n\ndata: {reply}\n\n");
            }
            _ => {
                let text = format!("reflected {API_KEY} {BEARER} {}", "x".repeat(1600));
                reply["error"] = json!({"code":-32000,"message":text});
            }
        }
        if body.is_empty() {
            body = reply.to_string();
        }
        respond(&mut stream, extra, &body).await;
    }
    delete(&listener).await;
}

#[tokio::test]
async fn http_session_pagination_sse_and_redacted_errors() {
    let Some(listener) = listen().await else {
        return;
    };
    let mcp = listener_manager(&listener);
    let task = tokio::spawn(http_mock(listener));
    let (rt, _) = runtime(
        vec![mcp.search_tool()],
        vec![batch(vec![echo("one", "http"), echo("two", "rpc")])],
    );
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ion.db");
    let session = rt.open_or_create(&db).await.unwrap();
    session.prompt("test HTTP MCP").await.unwrap();
    let entries = session.page(Seq(0), 128).await.unwrap();
    let errors: Vec<_> = entries
        .iter()
        .filter_map(|r| {
            let Entry::ToolResult {
                tool,
                model_view,
                artifact,
                status,
                ..
            } = &r.entry
            else {
                return None;
            };
            (tool == ECHO && *status == ToolStatus::Error).then_some((model_view, artifact))
        })
        .collect();
    let [(msg, Some(a)), (rpc, None)] = errors.as_slice() else {
        panic!("{errors:?}")
    };
    for text in [msg, rpc] {
        assert!(
            text.contains("[REDACTED]")
                && !text.contains(BEARER)
                && !text.contains(API_KEY)
                && !text.contains(QUERY)
        );
    }
    assert!(rpc.len() <= 1100);
    let history = SqliteHistory::open(&db).unwrap();
    let raw = history.artifact_slice(&a.id, 0, 1024).unwrap();
    let raw: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        raw["content"][0]["text"],
        "[REDACTED] [REDACTED] [REDACTED]"
    );
    session.close().await.unwrap();
    mcp.close().await.unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn http_cancel_notifies_the_request_id_then_deletes_the_session() {
    let Some(listener) = listen().await else {
        return;
    };
    let mcp = listener_manager(&listener);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        for (expected, headers, result) in [
            ("initialize", INIT, json!({"protocolVersion":"2025-03-26"})),
            ("notifications/initialized", JSON, Value::Null),
            (
                "tools/list",
                JSON,
                json!({"tools":[{"name":"echo","description":"Repeat","inputSchema":{"type":"object"}}]}),
            ),
        ] {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut stream, _, msg) = incoming(stream).await;
            assert_eq!(msg["method"], expected);
            if result.is_null() {
                stream.write_all(ACK).await.unwrap();
            } else {
                let reply = json!({"jsonrpc":"2.0","id":msg["id"],"result":result});
                respond(&mut stream, headers, &reply.to_string()).await;
            }
        }
        let (stream, _) = listener.accept().await.unwrap();
        let (_pending, _, call) = incoming(stream).await;
        assert_eq!(call["method"], "tools/call");
        tx.send(()).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, head, note) = incoming(stream).await;
        assert!(head.contains("mcp-session-id: fixture-session"));
        assert_eq!(
            note,
            json!({
                "jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":call["id"],"reason":"cancelled"}
            })
        );
        stream.write_all(ACK).await.unwrap();
        delete(&listener).await;
    });
    let (rt, _) = runtime(
        vec![mcp.search_tool()],
        vec![batch(vec![echo("cancel", "pending")])],
    );
    let s = rt.open_memory().await.unwrap();
    let turn = s
        .submit(ion_runtime::Message {
            role: ion_runtime::Role::User,
            parts: vec![ContentPart::Text("cancel HTTP".into())],
        })
        .await
        .unwrap()
        .turn();
    timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    s.interrupt().await.unwrap();
    s.wait(turn).await.unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        s.page(Seq(0), 128)
            .await
            .unwrap()
            .iter()
            .any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, status: ToolStatus::Unknown, .. } if tool == ECHO))
    );
    s.close().await.unwrap();
    mcp.close().await.unwrap();
}
