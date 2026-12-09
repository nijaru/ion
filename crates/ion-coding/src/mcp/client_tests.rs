#![allow(clippy::unwrap_used)]

use std::{env, fs};

use super::*;

#[tokio::test]
async fn a_rejected_initialize_surfaces_the_init_error() {
    let dir = tempfile::tempdir().unwrap();
    let python = env::split_paths(&env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg["method"] == "initialize":
        err = {"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32603,"message":"init refused"}}
        print(json.dumps(err), flush=True)
        break
"#;
    let cfg = config::McpConfig::from_json(
        &serde_json::to_vec(&json!({"servers":{"test":{
            "command":python, "args":["-u","-c",script], "cwd":dir.path()
        }}}))
        .unwrap(),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let close = CancellationToken::new();
    let gate = Gate::new(&cancel, &close);
    let err = match Client::connect(
        &cfg.servers["test"],
        &crate::ChildEnv::default(),
        &ion_runtime::Policy::default(),
        &gate,
    )
    .await
    {
        Ok(_) => panic!("expected a rejected initialize"),
        Err(err) => err,
    };
    assert!(
        matches!(err, ToolError::Failed(ref msg) if msg.contains("MCP initialization was rejected")),
        "{err}"
    );
}

#[tokio::test]
async fn tools_call_timeout_notifies_only_after_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let python = env::split_paths(&env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    if method == "initialize":
        reply = {"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-03-26"}}
        print(json.dumps(reply), flush=True)
    elif method == "tools/call":
        request_id = msg["id"]
    elif method == "notifications/cancelled":
        assert msg["params"] == {"requestId":request_id,"reason":"cancelled"}
        with open("cancelled", "w") as f:
            print(request_id, file=f)
        break
    else:
        assert method == "notifications/initialized"
"#;
    let cfg = config::McpConfig::from_json(
        &serde_json::to_vec(&json!({"servers":{"test":{
            "command":python, "args":["-u","-c",script], "cwd":dir.path()
        }}}))
        .unwrap(),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let close = CancellationToken::new();
    let mut gate = Gate::new(&cancel, &close);
    let mut client = Client::connect(
        &cfg.servers["test"],
        &crate::ChildEnv::default(),
        &ion_runtime::Policy::default(),
        &gate,
    )
    .await
    .unwrap();
    gate.end = Instant::now();
    let out = client.request("tools/call", json!({}), &gate).await;
    assert!(matches!(out, Err(ToolError::Failed(msg)) if msg.contains("timed out")));
    assert!(!dir.path().join("cancelled").exists());
    gate.end = Instant::now() + Duration::from_millis(200);
    let out = client.request("tools/call", json!({}), &gate).await;
    assert!(matches!(out, Err(ToolError::Unknown(msg)) if msg.contains("timed out")));
    client.close().await.unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("cancelled")).unwrap(),
        "3\n"
    );
}
