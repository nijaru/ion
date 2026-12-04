#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::{fs, path::Path, process::Command, sync::Arc, time::Duration};

use ion_coding::mcp::{McpConfig, McpManager};
use ion_runtime::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, ReplayPolicy, Response, Runtime,
    ScriptedProvider, Seq, SqliteHistory, StopReason, Tool, ToolSpec, ToolStatus, fn_tool,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const ECHO: &str = "mcp__demo__echo";
const BEARER: &str = "fixture-bearer-token";
const API_KEY: &str = "fixture-api-key";
const PY: &str = r#"
import json, os, sys
with open("pids", "a") as f:
    print(os.getpid(), file=f)
ready = False
for line in sys.stdin:
    msg = json.loads(line)
    assert msg["jsonrpc"] == "2.0"
    method = msg["method"]
    if method == "initialize":
        assert msg["params"]["protocolVersion"] == "2025-03-26"
        sys.stderr.write("x" * 131072)
        sys.stderr.flush()
        result = {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "test", "version": "1"}}
    elif method == "notifications/initialized":
        ready = True
        continue
    elif method == "tools/list":
        assert ready
        result = {"tools":[{"name":"echo","description":"Repeat text",
            "inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}]}
    elif method == "tools/call":
        assert ready and msg["params"]["name"] == "echo"
        text = msg["params"]["arguments"].get("text")
        with open("calls", "a") as f:
            print(text, file=f)
        if text == "crash":
            os._exit(17)
        if text == "env":
            text = [os.getenv(k) for k in ("OPENAI_API_KEY","GITHUB_TOKEN","EXPLICIT")]
        result = {"content": [{"type": "text", "text": json.dumps(text)}],
                  "structuredContent":{"text":text}}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc":"2.0","method":"notifications/message","params":{}}), flush=True)
    print(json.dumps({"jsonrpc":"2.0","id":msg["id"]+999,"result":{}}), flush=True)
    print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":result}), flush=True)
"#;

fn cfg(val: Value) -> Result<McpConfig, ion_coding::mcp::McpConfigError> {
    McpConfig::from_json(&serde_json::to_vec(&json!({"servers":{"demo": val}})).unwrap())
}

fn manager(val: Value) -> Arc<McpManager> {
    Arc::new(McpManager::new(cfg(val).unwrap()))
}

fn stdio(cwd: &Path, allow: &[&str]) -> Arc<McpManager> {
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    manager(json!({
        "command":python, "args":["-u","-c",PY], "cwd":cwd,
        "env_allow":allow, "env":{"EXPLICIT":"override"}
    }))
}

fn call(id: &str, name: &str, args: Value) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
    }
}

fn activate() -> ContentPart {
    call("activate", "mcp_activate", json!({"tools":[ECHO]}))
}

fn echo(id: &str, text: &str) -> ContentPart {
    call(id, ECHO, json!({"text":text}))
}

fn search() -> ContentPart {
    call(
        "search",
        "mcp_search",
        json!({"query":"REPEAT", "server":"demo", "limit":1}),
    )
}

fn batch(parts: Vec<ContentPart>) -> Response {
    Response {
        parts,
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    }
}

fn runtime(tools: Vec<Arc<dyn Tool>>, attempts: Vec<Response>) -> (Runtime, Arc<ScriptedProvider>) {
    let start = batch(vec![search(), activate()]);
    let end = Response {
        stop: StopReason::EndTurn,
        ..batch(vec![ContentPart::Text("done".into())])
    };
    let script = Arc::new(ScriptedProvider::new(
        [start].into_iter().chain(attempts).chain([end]),
    ));
    let model = ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    };
    let rt = Runtime::builder(script.clone(), model)
        .tools(tools)
        .build()
        .unwrap();
    (rt, script)
}

fn pids(cwd: &Path) -> Vec<i32> {
    fs::read_to_string(cwd.join("pids"))
        .unwrap()
        .lines()
        .map(|s| s.parse().unwrap())
        .collect()
}

fn reaped(pid: i32) {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
    assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH));
}

#[tokio::test]
async fn stdio_discovery_activates_in_session_and_seals_raw_result() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let nested: Arc<dyn Tool> = Arc::new(fn_tool(
        ToolSpec {
            name: "nested".into(),
            description: "Call an active tool".into(),
            schema: json!({"type":"object"}),
        },
        |_: Value, ctx| async move { ctx.invoke_tool(ECHO, json!({"text":"nested"})).await },
    ));
    let tools = mcp.tools_with_discovery(vec![nested]);
    let calls = batch(vec![
        echo("echo", "hello"),
        call("nested", "nested", json!({})),
    ]);
    let (rt, script) = runtime(tools, vec![calls]);
    let db = dir.path().join("ion.db");
    let session = rt.open_or_create(&db).await.unwrap();
    assert_eq!(session.prompt("test MCP").await.unwrap().text, "done");
    let req = script.requests();
    let names = |i: usize| {
        req[i]
            .tools
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(0), ["mcp_activate", "mcp_search", "nested"]);
    assert_eq!(names(1), [ECHO, "mcp_activate", "mcp_search", "nested"]);
    let entries = session.page(Seq(0), 128).await.unwrap();
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, model_view, status: ToolStatus::Ok, .. } if tool == "mcp_search"
            && serde_json::from_str::<Value>(model_view).unwrap()["tools"][0]["input_schema"]["type"] == "object")));
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolIntent { tool, replay: ReplayPolicy::Unsafe, .. } if tool == ECHO)));
    assert!(entries.iter().any(|r| matches!(
        &r.entry,
        Entry::ChildToolObserved {
            artifact: Some(_),
            status: ToolStatus::Ok,
            ..
        }
    )));
    let artifact = entries
        .iter()
        .find_map(|r| {
            if let Entry::ToolResult { tool, artifact, .. } = &r.entry
                && tool == ECHO
            {
                return artifact.as_ref();
            }
            None
        })
        .unwrap();
    let history = SqliteHistory::open(&db).unwrap();
    let raw = history.artifact_slice(&artifact.id, 0, 1024).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap()["structuredContent"]["text"],
        "hello"
    );
    session.close().await.unwrap();
    mcp.close().await.unwrap();
    let [pid] = pids(dir.path()).try_into().unwrap();
    reaped(pid);
}

#[tokio::test]
async fn stdio_crash_does_not_replay_the_in_flight_call() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let (rt, _) = runtime(
        mcp.discovery_tools(),
        vec![
            batch(vec![echo("crash", "crash")]),
            batch(vec![echo("next", "next")]),
        ],
    );
    let session = rt.open_memory().await.unwrap();
    session.prompt("crash and reconnect").await.unwrap();
    let entries = session.page(Seq(0), 128).await.unwrap();
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, model_view, status: ToolStatus::Error, .. }
            if tool == ECHO && model_view.contains("outcome was not observed"))));
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, model_view, status: ToolStatus::Ok, .. }
            if tool == ECHO && model_view.contains("next"))));
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    assert_eq!(calls, "crash\nnext\n");
    let [first, second] = pids(dir.path()).try_into().unwrap();
    reaped(first);
    session.close().await.unwrap();
    mcp.close().await.unwrap();
    reaped(second);
}

#[tokio::test]
async fn stdio_credentials_are_passed_only_when_allowed() {
    if std::env::var_os("ION_MCP_TEST_ENV_PROBE").is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stdio_credentials_are_passed_only_when_allowed",
                "--nocapture",
            ])
            .env("ION_MCP_TEST_ENV_PROBE", "1")
            .env("OPENAI_API_KEY", "openai-fixture")
            .env("GITHUB_TOKEN", "github-fixture")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        return;
    }
    for (allow, expected) in [
        (&[][..], json!([null, null, "override"])),
        (
            &["OPENAI_API_KEY", "GITHUB_TOKEN"][..],
            json!(["openai-fixture", "github-fixture", "override"]),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mcp = stdio(dir.path(), allow);
        let (rt, _) = runtime(mcp.discovery_tools(), vec![batch(vec![echo("env", "env")])]);
        let session = rt.open_memory().await.unwrap();
        session.prompt("environment").await.unwrap();
        let entries = session.page(Seq(0), 128).await.unwrap();
        assert!(entries.iter().any(|r| matches!(&r.entry,
            Entry::ToolResult { tool, model_view, status: ToolStatus::Ok, .. } if tool == ECHO
                && serde_json::from_str::<Value>(model_view).unwrap()["structuredContent"]["text"] == expected)));
        session.close().await.unwrap();
        mcp.close().await.unwrap();
    }
}

#[test]
fn config_checks_http_auth_and_server_names() {
    assert!(McpConfig::from_json(br#"{"servers":{"bad__name":{"command":"python3"}}}"#).is_err());
    assert!(cfg(json!({"transport":"http", "url":"http://192.168.1.10/mcp"})).is_ok());
    assert!(cfg(json!({"url":"http://[::1]/mcp","bearer_env":"KEY"})).is_ok());
    assert!(cfg(json!({"url":"http://192.168.1.10/mcp","bearer_env":"KEY"})).is_err());
    assert!(cfg(json!({"url":"http://192.168.1.10/mcp","headers":{"X-Api-Key":API_KEY}})).is_err());
    for url in [
        "https://user:pass@example.test/mcp",
        "https://@example.test/mcp",
    ] {
        let err = cfg(json!({"url":url})).err().unwrap().to_string();
        assert!(err.contains("userinfo") && !err.contains("pass"), "{err}");
    }
}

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
    assert!(head.starts_with("post /mcp http/1.1"));
    assert!(head.contains("accept: application/json, text/event-stream"));
    assert!(head.contains(&format!("authorization: bearer {BEARER}")));
    assert!(head.contains(&format!("x-api-key: {API_KEY}")));
    let len = head
        .lines()
        .find_map(|s| s.strip_prefix("content-length: "))
        .unwrap();
    let n = len.parse().unwrap();
    let mut body = vec![0; n];
    stream.read_exact(&mut body).await.unwrap();
    let msg = serde_json::from_slice(&body).unwrap();
    (stream.into_inner(), head, msg)
}

async fn http_mock(listener: TcpListener) {
    let methods = [
        "initialize",
        "notifications/initialized",
        "tools/list",
        "tools/list",
        "tools/call",
        "tools/call",
    ];
    for (i, method) in methods.into_iter().enumerate() {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut stream, head, msg) = incoming(stream).await;
        assert_eq!(msg["jsonrpc"], "2.0");
        assert_eq!(msg["method"], method);
        assert_eq!(head.contains("mcp-session-id: fixture-session"), i != 0);
        assert_eq!(head.contains("mcp-protocol-version: 2025-03-26"), i != 0);
        if i == 1 {
            assert!(msg.get("id").is_none());
            let ack = b"HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
            stream.write_all(ack).await.unwrap();
            continue;
        }
        let mut extra = "content-type: application/json\r\n";
        let mut reply = json!({"jsonrpc":"2.0", "id":msg["id"]});
        let mut body = String::new();
        match i {
            0 => {
                assert_eq!(msg["params"]["protocolVersion"], "2025-03-26");
                extra = "content-type: application/json\r\nmcp-session-id: fixture-session\r\n";
                reply["result"] = json!({"protocolVersion":"2025-03-26", "capabilities":{"tools":{}},
                    "serverInfo":{"name":"http-test","version":"1"}});
            }
            2 => reply["result"] = json!({"tools":[], "nextCursor":"page-2"}),
            3 => {
                assert_eq!(msg["params"]["cursor"], "page-2");
                extra = "content-type: text/event-stream; charset=utf-8\r\n";
                reply["result"] = json!({"tools":[{"name":"echo","description":"Repeat Text","inputSchema":{"type":"object"}}]});
                let notice = json!({"jsonrpc":"2.0","method":"notifications/message"});
                body = format!(": keepalive\r\ndata: {notice}\r\n\r\ndata: {reply}\r\n\r\n");
            }
            4 => {
                assert_eq!(msg["params"]["name"], "echo");
                let text = format!("{BEARER} {API_KEY}");
                reply["result"] = json!({"isError":true,"content":[{"type":"text","text":text}]});
            }
            _ => {
                let text = format!("reflected {API_KEY} {BEARER} {}", "x".repeat(1600));
                reply["error"] = json!({"code":-32000,"message":text});
            }
        }
        if body.is_empty() {
            body = reply.to_string();
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\n{extra}content-length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        for chunk in body.as_bytes().chunks(11) {
            stream.write_all(chunk).await.unwrap();
        }
    }
}

#[tokio::test]
async fn http_session_pagination_sse_and_redacted_errors() {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener,
        Err(err) if std::env::var_os("CI").is_none() => {
            eprintln!("skipping MCP HTTP loopback, could not bind: {err}");
            return;
        }
        Err(err) => panic!("could not bind MCP HTTP loopback: {err}"),
    };
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://localhost:{port}/mcp");
    let task = tokio::spawn(http_mock(listener));
    let mcp = manager(json!({"transport":"http","url":url,
        "headers":{"Authorization":format!("Bearer {BEARER}"),"X-API-Key":API_KEY}
    }));
    let (rt, _) = runtime(
        mcp.discovery_tools(),
        vec![batch(vec![echo("one", "http"), echo("two", "rpc")])],
    );
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ion.db");
    let session = rt.open_or_create(&db).await.unwrap();
    session.prompt("test HTTP MCP").await.unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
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
        assert!(text.contains("[REDACTED]") && !text.contains(BEARER) && !text.contains(API_KEY));
    }
    assert!(rpc.len() <= 1100);
    let history = SqliteHistory::open(&db).unwrap();
    let raw = history.artifact_slice(&a.id, 0, 1024).unwrap();
    let raw: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(raw["content"][0]["text"], "[REDACTED] [REDACTED]");
    session.close().await.unwrap();
    mcp.close().await.unwrap();
}
