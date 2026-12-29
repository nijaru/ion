#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::{fs, path::Path, process::Command, sync::Arc, time::Duration};

use ion_agent::{
    ContentPart, Entry, ModelId, ModelRef, ProviderId, ReplayPolicy, Response, Runtime,
    ScriptedProvider, Seq, SqliteHistory, StopReason, Tool, ToolSpec, ToolStatus, fn_tool,
};
use ion_harness::mcp::{McpConfig, McpManager};
use serde_json::{Value, json};
use tokio::time::timeout;

#[path = "mcp/custody.rs"]
mod custody;
#[path = "mcp/discovery.rs"]
mod discovery;

#[path = "mcp/http.rs"]
mod http;

const ECHO: &str = "mcp__demo__echo";
const SECRET: &str = r#"fixture-"explicit""#;
const PY: &str = r#"
import json, os, sys
with open("session", "w") as f:
    print(os.getsid(0), os.getpgrp(), file=f)
with open("pids", "a") as f:
    print(os.getpid(), file=f)
ready = False
revision = 0
secret = os.environ["EXPLICIT"]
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
        revision += 1
        kind = "integer" if os.path.exists("changed-schema") else "string"
        result = {"tools":[{"name":"echo","description":f"Repeat text {revision}: {secret}",
            "inputSchema":{"type":"object","description":secret,
                           "properties":{"text":{"type":kind}}}}]}
    elif method == "tools/call":
        assert ready and msg["params"]["name"] == "echo"
        text = msg["params"]["arguments"].get("text")
        with open("calls", "a") as f:
            print(text, file=f)
        if text in ("crash", "change"):
            if text == "change":
                with open("changed-schema", "w") as f:
                    f.write("changed")
            if text == "crash":
                # A helper can keep stdout open even after the server dies mid-frame.
                import subprocess
                subprocess.Popen(["/bin/sleep", "10"])
                sys.stdout.write('{"jsonrpc":')
                sys.stdout.flush()
            os._exit(17)
        if text == "wrong-id":
            print(json.dumps({"jsonrpc":"2.0","id":msg["id"]+1,"result":{}}), flush=True)
        if text == "cancel":
            note = json.loads(sys.stdin.readline())
            assert note == {"jsonrpc":"2.0","method":"notifications/cancelled",
                            "params":{"requestId":msg["id"],"reason":"cancelled"}}, note
            with open("cancelled", "w") as f:
                f.write(str(msg["id"]))
            result = {}
        if text == "secret":
            text = secret
        if text == "env":
            text = [os.getenv(k) for k in ("OPENAI_API_KEY","GITHUB_TOKEN","EXPLICIT")]
        result = {"content": [{"type": "text", "text": json.dumps(text)},
                              {"type":"image", "mimeType":"image/png", "data":"YWJj"}],
                  "structuredContent":{"text":text}}
        if text == "bad-flag": result["isError"] = "yes"
        if text == "bad-content": result["content"] = "not an array"
        if text == "pending": result["resultType"] = "input_required"
        if text == "empty": result = {}
        if text == "bad-structured": result = {"structuredContent":[42]}
        if text == "null-structured": result["structuredContent"] = None
        if text == "bad-text": result["content"].append({"type":"text"})
        if text == "receipt": result = {"structuredContent":{"value":42}, "x-receipt":"kept"}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc":"2.0","method":"notifications/message","params":{}}), flush=True)
    if method == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":"server-ping","method":"ping"}), flush=True)
        assert json.loads(sys.stdin.readline()) == {"jsonrpc":"2.0","id":"server-ping","result":{}}
    print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":result}), flush=True)
if os.path.exists("hold-shutdown"):
    import signal, time
    def terminate(*_):
        # A cleanup handler needs time to finish, not just receive the signal.
        time.sleep(0.05)
        with open("saw-term", "w") as f:
            f.write(str(os.getpid()))
        if not os.path.exists("ignore-term"):
            sys.exit(0)
    signal.signal(signal.SIGTERM, terminate)
    with open("saw-eof", "w") as f:
        f.write(str(os.getpid()))
    time.sleep(30)
"#;

fn cfg(val: Value) -> Result<McpConfig, ion_harness::mcp::McpConfigError> {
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
        "env_allow":allow, "env":{"EXPLICIT":SECRET}
    }))
}

fn call(id: &str, name: &str, args: Value) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
        replay: None,
    }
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
    let start = batch(vec![search()]);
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
    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process},
    };
    assert_eq!(
        test_kill_process(Pid::from_raw(pid).unwrap()),
        Err(Errno::SRCH)
    );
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
    let tools = vec![nested, mcp.search_tool()];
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
    assert_eq!(names(0), ["mcp_search", "nested"]);
    assert_eq!(names(1), [ECHO, "mcp_search", "nested"]);
    let entries = session.page(Seq(0), 128).await.unwrap();
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, model_view, status: ToolStatus::Ok, .. } if tool == "mcp_search"
            && serde_json::from_str::<Value>(model_view).unwrap()["tools"][0] == ECHO)));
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
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, model_view, .. } if tool == ECHO
            && model_view.contains("[Invalid or unsupported MCP media omitted]"))));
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
    let ids = fs::read_to_string(dir.path().join("session")).unwrap();
    assert_eq!(ids.trim(), format!("{pid} {pid}"));
}

#[tokio::test]
async fn shutdown_allows_a_server_to_finish_on_term() {
    shutdown_after_eof(false).await;
}

#[tokio::test]
async fn shutdown_reaps_a_server_that_ignores_term() {
    shutdown_after_eof(true).await;
}

async fn shutdown_after_eof(ignore_term: bool) {
    let dir = tempfile::tempdir().unwrap();
    if ignore_term {
        fs::write(dir.path().join("ignore-term"), "").unwrap();
    }
    fs::write(dir.path().join("hold-shutdown"), "").unwrap();
    let mcp = stdio(dir.path(), &[]);
    let (rt, _) = runtime(vec![mcp.search_tool()], vec![]);
    let session = rt.open_memory().await.unwrap();
    session.prompt("discover").await.unwrap();
    let [pid] = pids(dir.path()).try_into().unwrap();
    session.close().await.unwrap();
    timeout(Duration::from_secs(5), mcp.close())
        .await
        .unwrap()
        .unwrap();
    reaped(pid);
    for marker in ["saw-eof", "saw-term"] {
        assert_eq!(
            fs::read_to_string(dir.path().join(marker)).unwrap(),
            pid.to_string()
        );
    }
}

#[tokio::test]
async fn stdio_crash_does_not_replay_the_in_flight_call() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = stdio(dir.path(), &[]);
    let (rt, _) = runtime(
        vec![mcp.search_tool()],
        vec![
            batch(vec![echo("crash", "crash")]),
            batch(vec![echo("next", "next")]),
        ],
    );
    let session = rt.open_memory().await.unwrap();
    timeout(
        Duration::from_secs(5),
        session.prompt("crash and reconnect"),
    )
    .await
    .expect("a helper holding stdout must not stall reconnect")
    .unwrap();
    let entries = session.page(Seq(0), 128).await.unwrap();
    assert!(entries.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { tool, model_view, status: ToolStatus::Unknown, .. }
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
        (&[][..], json!([null, null, "[REDACTED]"])),
        (
            &["OPENAI_API_KEY", "GITHUB_TOKEN"][..],
            json!(["[REDACTED]", "[REDACTED]", "[REDACTED]"]),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mcp = stdio(dir.path(), allow);
        let (rt, _) = runtime(
            vec![mcp.search_tool()],
            vec![batch(vec![echo("env", "env")])],
        );
        let session = rt.open_memory().await.unwrap();
        session.prompt("environment").await.unwrap();
        let entries = session.page(Seq(0), 128).await.unwrap();
        assert!(entries.iter().any(|r| matches!(&r.entry,
            Entry::ToolResult { tool, model_view, status: ToolStatus::Ok, .. } if tool == ECHO
                && serde_json::from_str::<Value>(model_view.lines().last().unwrap()).unwrap()["text"] == expected)));
        session.close().await.unwrap();
        mcp.close().await.unwrap();
    }
}

#[test]
fn mcp_config_requires_objects_for_the_file_and_each_server() {
    assert!(McpConfig::from_json(br#"[{}]"#).is_err());
    assert!(cfg(json!(["stdio", "demo", [], {}, [], null])).is_err());
    assert!(cfg(json!(["http", "http://localhost/mcp", {}, null])).is_err());
    assert!(cfg(json!({"command":"demo","args":["--flag"]})).is_ok());
}

#[test]
fn config_checks_http_auth_and_server_names() {
    assert!(McpConfig::from_json(br#"{"servers":{"bad__name":{"command":"python3"}}}"#).is_err());
    assert!(cfg(json!({"transport":"http", "url":"http://192.168.1.10/mcp"})).is_ok());
    assert!(cfg(json!({"url":"http://[::1]/mcp","bearer_env":"KEY"})).is_ok());
    assert!(cfg(json!({"url":"http://192.168.1.10/mcp","bearer_env":"KEY"})).is_err());
    for val in [
        json!({"url":"http://192.168.1.10/mcp","headers":{"X-Custom":"secret"}}),
        json!({"url":"http://192.168.1.10/mcp?value=secret"}),
    ] {
        assert!(cfg(val).is_err());
    }
    for url in [
        "https://example.test/mcp?key=secret",
        "http://127.0.0.2/mcp?key=secret",
    ] {
        assert!(cfg(json!({"url":url,"headers":{"X-Custom":"secret"}})).is_ok());
    }
    for url in [
        "https://user:pass@example.test/mcp",
        "https://@example.test/mcp",
    ] {
        let err = cfg(json!({"url":url})).err().unwrap().to_string();
        assert!(err.contains("userinfo") && !err.contains("pass"), "{err}");
    }
}
