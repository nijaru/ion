use ion_agent::{ToolError, ToolOutput, fn_tool};
use ion_proto::acp::{self, SessionFactory};
use ion_session::{ReplayPolicy, SqliteHistory, ToolStatus};

use super::*;

async fn init(client: &mut Client) {
    client
        .send(req("init", "initialize", json!({"protocolVersion":1})))
        .await;
    let res = client.reply("init").await;
    assert_eq!(res["result"]["protocolVersion"], 1);
    assert_eq!(res["result"]["agentCapabilities"]["loadSession"], true);
}

fn req(id: &str, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
}

fn setup(dir: &Dir) -> Value {
    json!({"cwd":dir.0, "mcpServers":[]})
}

fn prompt(id: &str, session: &Value, text: &str) -> Value {
    req(
        id,
        "session/prompt",
        json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
    )
}

#[tokio::test]
async fn lifecycle_streams_tool_and_text_updates_cancels_and_loads_passively() {
    let starts = Arc::new(Semaphore::new(0));
    let exits = Arc::new(Semaphore::new(0));
    let count = Arc::new(AtomicUsize::new(0));
    let run = {
        let (starts, exits, count) = (starts.clone(), exits.clone(), count.clone());
        move |_: Value, ctx: ion_agent::ToolContext| {
            let (starts, exits, count) = (starts.clone(), exits.clone(), count.clone());
            async move {
                let n = count.fetch_add(1, Ordering::Relaxed);
                if n != 0 {
                    starts.add_permits(1);
                    ctx.cancel.cancelled().await;
                    exits.add_permits(1);
                    return Err(ToolError::Cancelled);
                }
                Ok(ToolOutput {
                    model_view: "tool output".into(),
                    ..ToolOutput::default()
                })
            }
        }
    };
    let tool = fn_tool(spec(), run).with_replay(ReplayPolicy::Idempotent);
    let script = Arc::new(ScriptedProvider::new([
        response(
            StopReason::ToolUse,
            vec![ContentPart::Text("working".into()), call("first")],
        ),
        say("done"),
        response(StopReason::ToolUse, vec![call("cancel")]),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let dir = Dir::new();
    let store = dir.0.join("sessions");
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt.clone(), &store), rx, tx));

    init(&mut client).await;
    client.send(req("new", "session/new", setup(&dir))).await;
    let id = client.reply("new").await["result"]["sessionId"].clone();
    let path = store.join(id.as_str().unwrap()).join("journal.db");
    client.send(prompt("p1", &id, "do work")).await;
    let mut updates = Vec::new();
    loop {
        let msg = client.recv().await.0;
        if msg["id"] == "p1" {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        assert_eq!(msg["method"], "session/update");
        assert_eq!(msg["params"]["sessionId"], id);
        updates.push(msg["params"]["update"].clone());
    }
    let text: String = updates
        .iter()
        .filter_map(|m| m["content"]["text"].as_str())
        .collect();
    assert_eq!(text, "workingdone");
    let call = updates
        .iter()
        .find(|m| m["sessionUpdate"] == "tool_call")
        .unwrap();
    let result = updates.iter().find(|m| m["status"] == "completed").unwrap();
    assert_eq!(result["sessionUpdate"], "tool_call_update");
    assert_eq!(call["toolCallId"], result["toolCallId"]);
    assert_eq!(result["content"][0]["content"]["text"], "tool output");

    client.send(prompt("p2", &id, "cancel work")).await;
    started(&starts).await;
    client
        .send(json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":id}}))
        .await;
    let (msg, _) = client
        .find(|msg| msg["params"]["update"]["status"] == "failed")
        .await;
    let cancelled = &msg["params"]["update"];
    assert_eq!(cancelled["sessionUpdate"], "tool_call_update");
    assert!(
        cancelled["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Tool outcome unknown; verify before retrying.")
    );
    assert_eq!(
        client.reply("p2").await["result"]["stopReason"],
        "cancelled"
    );
    assert_eq!(exits.available_permits(), 1);
    client.eof().await;
    joined(task).await;

    let mut db = SqliteJournal::open_existing(&path).unwrap();
    let (turn, _) = suspend(&rt, &mut db);
    let head = db.head().unwrap();
    let active = head.active.as_ref().unwrap();
    assert!(
        active
            .pending_intents
            .values()
            .all(|p| p.replay == ReplayPolicy::Idempotent)
    );
    let rev = head.rev;
    drop(db);

    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &store), rx, tx));
    init(&mut client).await;
    let mut load = setup(&dir);
    load["sessionId"] = id.clone();
    let wrong = Dir::new();
    let mut mismatch = setup(&wrong);
    mismatch["sessionId"] = id.clone();
    client.send(req("mismatch", "session/load", mismatch)).await;
    let res = client.reply("mismatch").await;
    assert!(
        res["error"]["message"]
            .as_str()
            .unwrap()
            .contains("saved session workspace")
    );
    assert!(SqliteJournal::open_existing(&path).is_ok());
    let binding = path.with_file_name("cwd");
    let bytes = std::fs::read(&binding).unwrap();
    std::fs::remove_file(&binding).unwrap();
    client
        .send(req("missing", "session/load", load.clone()))
        .await;
    assert_eq!(client.reply("missing").await["error"]["code"], -32603);
    #[cfg(unix)]
    {
        let file = path.with_file_name("elsewhere");
        std::fs::write(&file, &bytes).unwrap();
        std::os::unix::fs::symlink(file, &binding).unwrap();
        client.send(req("link", "session/load", load.clone())).await;
        assert!(client.reply("link").await.get("error").is_some());
        std::fs::remove_file(&binding).unwrap();
    }
    std::fs::write(binding, bytes).unwrap();
    client.send(req("load", "session/load", load)).await;
    let mut updates = Vec::new();
    loop {
        let msg = client.recv().await.0;
        if msg["id"] == "load" {
            assert_eq!(msg["result"], json!({}));
            break;
        }
        updates.push(msg["params"]["update"].clone());
    }
    assert!(updates.iter().any(
        |m| m["sessionUpdate"] == "user_message_chunk" && m["content"]["text"] == "unfinished"
    ));
    assert!(
        updates
            .iter()
            .any(|m| m["sessionUpdate"] == "tool_call_update" && m["status"] == "in_progress")
    );
    assert!(updates.contains(cancelled));
    client.send(prompt("paused", &id, "new work")).await;
    let err = client.reply("paused").await;
    assert_eq!(err["error"]["code"], -32603);
    let msg = err["error"]["message"].as_str().unwrap();
    assert!(msg.contains("interrupted turn") && msg.contains("start a new session"));
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert_eq!(script.requests().len(), 3);
    let db = SqliteHistory::open(&path).unwrap();
    assert_eq!(db.rev().unwrap(), rev);
    assert_eq!(db.unfinished_turn().unwrap().unwrap().turn.0, turn);
    let records = db.page(ion_session::Seq(0), 64).unwrap();
    assert!(records.iter().any(|rec| matches!(
        rec.entry,
        ion_session::Entry::ToolResult {
            status: ToolStatus::Unknown,
            ..
        }
    )));
    client.eof().await;
    joined(task).await;
    assert_eq!(
        SqliteJournal::open_existing(&path)
            .unwrap()
            .head()
            .unwrap()
            .rev,
        rev
    );
}

#[tokio::test]
async fn json_rpc_errors_have_standard_codes_and_cancel_notification_has_no_reply() {
    let rt = Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    client.tx.write_all(b"{\n").await.unwrap();
    assert_eq!(client.recv().await.0["error"]["code"], -32700);
    client
        .send(json!({"jsonrpc":"2.0", "id":{}, "method":"test"}))
        .await;
    let err = client.recv().await.0;
    assert_eq!(err["id"], Value::Null);
    assert_eq!(err["error"]["code"], -32600);
    client
        .send(req(
            &"\n".repeat(2048),
            "initialize",
            json!({"protocolVersion":1}),
        ))
        .await;
    let (err, bytes) = client.recv().await;
    assert!(bytes < 256);
    assert_eq!(err.get("id"), Some(&Value::Null));
    assert_eq!(err["error"]["code"], -32600);
    client.send(req("x", "unknown", json!({}))).await;
    assert_eq!(client.reply("x").await["error"]["code"], -32601);
    client.send(req("x", "session/new", json!({}))).await;
    assert_eq!(client.reply("x").await["error"]["code"], -32602);
    client.send(req("x", "session/new", setup(&dir))).await;
    assert_eq!(client.reply("x").await["error"]["code"], -32600);
    client
        .send(json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":"unknown"}}))
        .await;
    init(&mut client).await;
    client
        .send(prompt("unknown", &json!("unknown"), "work"))
        .await;
    assert_eq!(client.reply("unknown").await["error"]["code"], -32602);
    client
        .send(req(
            "missing",
            "session/load",
            json!({"sessionId":"dead","cwd":dir.0}),
        ))
        .await;
    assert_eq!(client.reply("missing").await["error"]["code"], -32002);
    client.eof().await;
    joined(task).await;
}

#[tokio::test]
async fn prompt_maps_max_tokens_and_model_failure() {
    let script = ScriptedProvider::new([response(StopReason::MaxTokens, vec![])]);
    let rt = Runtime::builder(script, model()).build().unwrap();
    let dir = Dir::new();
    let (mut client, rx, tx) = Client::connect(4096);
    let task = tokio::spawn(acp::serve(SessionFactory::new(rt, &dir.0), rx, tx));
    init(&mut client).await;
    client.send(req("new", "session/new", setup(&dir))).await;
    let id = client.reply("new").await["result"]["sessionId"].clone();
    client.send(prompt("p", &id, "work")).await;
    assert_eq!(
        client.reply("p").await["result"]["stopReason"],
        "max_tokens"
    );

    client.send(prompt("p", &id, "work")).await;
    let err = client.reply("p").await;
    assert_eq!(err["error"]["code"], -32603);
    assert!(err.get("result").is_none());
    client.eof().await;
    joined(task).await;
}

#[path = "acp_regressions.rs"]
mod regressions;

#[path = "acp_sessions.rs"]
mod sessions;
