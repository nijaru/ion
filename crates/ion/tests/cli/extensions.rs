use super::*;

fn names(req: &Value) -> Vec<&str> {
    req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect()
}

pub(super) async fn call(sock: &TcpListener, name: &str, args: Value) -> Value {
    request(
        sock,
        &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":format!("call_{name}"),"function":{"name":name,"arguments":args.to_string()}}
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ],
    )
    .await
}

async fn finish(sock: &TcpListener) -> Value {
    request(
        sock,
        &[
            json!({"choices":[{"index":0,"delta":{"content":"done"}}]}),
            json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
        ],
    )
    .await
}

#[tokio::test]
async fn gateway_reasoning_format_is_per_model_including_tool_followups() {
    let cli = Cli::new();
    let sock = listen().await;
    fs::create_dir_all(cli.home()).unwrap();
    let config = json!({"providers":[{
        "id":"gateway","endpoint":format!("http://{}/v1",sock.local_addr().unwrap()),
        "wire":"chat","chat_token_field":"max_tokens",
        "models":[
            {"id":"vendor/flash","chat_reasoning":"deepseek","default_effort":"Max","enabled_efforts":["Off","Low","High","Max"]},
            {"id":"plain","default_effort":"Low"}
        ]
    }]});
    fs::write(cli.home().join("config.json"), config.to_string()).unwrap();
    fs::write(cli.path().join("data"), "fixture").unwrap();
    for (id, effort) in [
        ("gateway/vendor/flash", "max"),
        ("gateway/vendor/flash:off", "off"),
        ("gateway/plain", "low"),
    ] {
        let server = async {
            let initial = call(&sock, "read", json!({"path":"data"})).await;
            let follow = finish(&sock).await;
            for req in [&initial, &follow] {
                assert!(req["max_tokens"].is_number());
                if effort == "low" {
                    assert!(req.get("thinking").is_none());
                    assert_eq!(req["reasoning_effort"], "low");
                } else {
                    assert_eq!(req["model"], "vendor/flash");
                    if effort == "off" {
                        assert_eq!(req["thinking"]["type"], "disabled");
                        assert!(req.get("reasoning_effort").is_none());
                    } else {
                        assert_eq!(req["thinking"]["type"], "enabled");
                        assert_eq!(req["reasoning_effort"], "max");
                    }
                }
            }
            let assistant = follow["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "assistant")
                .unwrap();
            assert_eq!(
                assistant.get("reasoning_content").is_some(),
                effort != "low"
            );
        };
        let args = ["--model", id, "--no-session", "-p", "test"];
        let (out, ()) = tokio::join!(cli.run(&args), server);
        success(out);
    }
}

#[tokio::test]
async fn continue_never_promotes_a_delegated_journal_to_a_parent_session() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    fs::create_dir(cli.path().join("nested")).unwrap();
    let server = async {
        call(
            &sock,
            "subagent",
            json!({"prompt":"delegated task", "cwd":"nested"}),
        )
        .await;
        let child = finish(&sock).await;
        assert!(child["messages"].to_string().contains("delegated task"));
        assert_eq!(names(&child), ["read"]);
        let parent = finish(&sock).await;
        assert!(
            parent["messages"]
                .to_string()
                .contains("New child defaults: read.")
        );
        let result = parent["messages"].as_array().unwrap().last().unwrap();
        decode(result["content"].as_str().unwrap())
    };
    let (out, child) = tokio::join!(cli.run(&["--tools", "+subagent", "-p", "delegate"]), server);
    success(out);
    let path = child["journal"].as_str().unwrap();
    let doc = decode(&success(cli.run(&["inspect", path, "--json"]).await));
    assert_eq!(doc["turns"], 1);
    assert_eq!(doc["session"], child["resume"]);
    let id = child["resume"].as_str().unwrap();
    assert_eq!(
        doc,
        decode(&success(cli.run(&["inspect", id, "--json"]).await))
    );
    assert!(doc["delegation"]["parent"].is_string());
    assert_eq!(doc["delegation"]["occurrence"]["idx"], 0);
    let parent = doc["delegation"]["parent"].as_str().unwrap();
    let listing = success(cli.run(&["inspect", parent, "--children"]).await);
    assert!(listing.contains(id) && listing.contains(path), "{listing}");
    drop(sock);
    let out = cli.run(&["--cwd", "nested", "-c", "-p", "continue"]).await;
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("No previous session"), "{err}");
    // Delegated child journals are inspectable by ID or path, never opened as root sessions.
    let by_path = cli.run(&["--session", path, "-p", "hijack"]).await;
    assert!(!by_path.status.success());
    assert!(
        String::from_utf8_lossy(&by_path.stderr).contains("cannot be opened as root sessions"),
        "{}",
        String::from_utf8_lossy(&by_path.stderr)
    );
    let by_id = cli.run(&["--session", id, "-p", "hijack"]).await;
    assert!(!by_id.status.success());
    assert!(
        String::from_utf8_lossy(&by_id.stderr).contains("No saved session matches"),
        "{}",
        String::from_utf8_lossy(&by_id.stderr)
    );
}

#[tokio::test]
async fn inspect_finds_parallel_children_after_process_loss_before_either_result() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let mut app = cli
        .cmd([
            "--session",
            "parent.db",
            "--tools",
            "+subagent",
            "-p",
            "delegate",
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let prompts = ["investigate maple", "investigate elm"];
    let list = ["inspect", "parent.db", "--children", "--json"];
    let live = timeout(WAIT, async {
        let calls = prompts
            .iter()
            .enumerate()
            .map(|(index, prompt)| {
                json!({
                    "index":index, "id":format!("child_{index}"),
                    "function":{"name":"subagent","arguments":json!({"prompt":prompt}).to_string()}
                })
            })
            .collect::<Vec<_>>();
        request(
            &sock,
            &[
                json!({"choices":[{"index":0,"delta":{"tool_calls":calls}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ],
        )
        .await;
        // Hold both requests open so neither child can report before the kill.
        let (mut first, _) = sock.accept().await.unwrap();
        read_request(&mut first).await;
        let (mut second, _) = sock.accept().await.unwrap();
        read_request(&mut second).await;
        let live = cli.run(&list).await;
        app.kill().await.unwrap();
        decode(&success(live))
    })
    .await
    .unwrap();

    let parent = decode(&success(cli.run(&["inspect", "parent.db", "--json"]).await));
    let entries = parent["entries"].as_array().unwrap();
    assert!(!entries.iter().any(|r| r["entry"]["kind"] == "tool_result"));
    let intents: Vec<_> = entries
        .iter()
        .map(|r| &r["entry"])
        .filter(|e| e["kind"] == "tool_intent")
        .collect();
    assert_eq!(intents.len(), 2);
    let listing = decode(&success(cli.run(&list).await));
    assert_eq!(listing, live);
    assert_eq!(listing["skipped"], 0);
    assert_eq!(listing["session"], parent["session"]);
    let children = listing["children"].as_array().unwrap();
    assert_eq!(children.len(), 2);
    for (idx, child) in children.iter().enumerate() {
        let occ = &child["occurrence"];
        assert_eq!(occ["idx"], idx);
        assert!(
            intents
                .iter()
                .any(|e| e["occ"] == *occ && e["args"]["prompt"] == prompts[idx])
        );
        let path = child["journal"].as_str().unwrap();
        let doc = decode(&success(cli.run(&["inspect", path, "--json"]).await));
        assert_eq!(doc["session"], child["child_id"]);
        assert_eq!(doc["delegation"]["parent"], parent["session"]);
        assert_eq!(doc["delegation"]["occurrence"], *occ);
        assert!(doc["entries"].to_string().contains(prompts[idx]));
    }
}

#[tokio::test]
async fn code_mode_uses_the_same_workspace_tools_as_direct_calls() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let server = async {
        let code = r#"
assert [t["name"] for t in list_tools()] == ["bash", "edit", "find", "grep", "read", "web_fetch", "web_search", "write"]
r = call_tool("bash", {"command": "printf 'Maple' > tree.txt", "timeout": 5})
assert r["ok"]
paths = call_tool("grep", {"glob": "*.txt", "pattern": "maple", "ignoreCase": True, "mode": "files"})
path = paths["output"]
assert path == "tree.txt"
page = call_tool("read", {"path": path})["output"]
assert "Maple" in page
digest = page.split()[0].split("=")[1]
e = call_tool("edit", {"path": path, "base_digest": digest, "edits": [{"oldText": "Maple", "newText": "Cedar"}]})
assert e["ok"]
call_tool("read", {"path": "tree.txt"})["output"]
"#;
        let req = call(&sock, "codemode", json!({"code":code})).await;
        assert!(!names(&req).contains(&"toolbox"));
        finish(&sock).await
    };
    let (out, req) = timeout(WAIT, async {
        tokio::join!(
            cli.run(&["--tools", "+codemode,+grep,+find", "-p", "check"]),
            server
        )
    })
    .await
    .unwrap();
    success(out);
    let result = req["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        result.contains("host_calls=6") && result.contains("Cedar"),
        "{result}"
    );
    assert_eq!(
        fs::read_to_string(cli.path().join("tree.txt")).unwrap(),
        "Cedar"
    );
}

#[tokio::test]
async fn read_only_codemode_journals_nested_read() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    fs::write(cli.path().join("answer.txt"), "nested read fixture\n").unwrap();
    fs::write(cli.home().join("mcp.json"), "invalid MCP config").unwrap();
    let srv = tokio::spawn(async move {
        let code = r#"
assert [tool["name"] for tool in list_tools()] == ["find", "grep", "ls", "read"]
for name, args in [("bash", {"command": "echo bad"}), ("compact", {})]:
    try:
        call_tool(name, args)
        assert False
    except RuntimeError:
        pass
out = call_tool("read", {"path": "answer.txt"})
assert out["ok"]
out["output"]
"#;
        let req = call(&sock, "codemode", json!({"code":code})).await;
        assert_eq!(
            names(&req),
            ["codemode", "compact", "find", "grep", "ls", "read"]
        );
        let code = req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "codemode")
            .unwrap();
        assert_eq!(code["function"]["parameters"]["required"], json!(["code"]));
        assert_eq!(
            code["function"]["parameters"]["properties"]["input"]["type"],
            "object"
        );
        let req = finish(&sock).await;
        assert!(
            req["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("nested read fixture")
        );
    });
    let out = cli
        .run(&[
            "--session",
            "code.db",
            "--read-only",
            "--tools",
            "+codemode,+compact",
            "-p",
            "read the answer",
        ])
        .await;
    assert_eq!(success(out), "done\n");
    timeout(WAIT, srv).await.unwrap().unwrap();
    let out = success(cli.run(&["inspect", "code.db", "--json"]).await);
    let journal = decode(&out);
    let entries = journal["entries"].as_array().unwrap();
    let parent = entries
        .iter()
        .find(|r| r["entry"]["kind"] == "tool_intent" && r["entry"]["tool"] == "codemode")
        .unwrap();
    let child = entries
        .iter()
        .find(|r| r["entry"]["kind"] == "child_tool_intent")
        .unwrap();
    assert_eq!(child["entry"]["parent"], parent["entry"]["occ"]);
    assert_eq!(child["entry"]["tool"], "read");
    let observed = entries
        .iter()
        .find(|r| r["entry"]["kind"] == "child_tool_observed")
        .unwrap();
    assert_eq!(observed["entry"]["occ"]["seq"], child["seq"]);
    assert_eq!(observed["entry"]["occ"]["idx"], 0);
    assert_eq!(observed["entry"]["status"], "Ok");
    assert!(
        observed["entry"]["model_view"]
            .as_str()
            .unwrap()
            .contains("nested read fixture")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn code_mode_sees_activated_mcp_tools_and_cli_reaps_server() {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};

    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    success(
        cli.run(&[
            "use",
            "local",
            "unused",
            "--wire",
            "chat",
            "--endpoint",
            &url,
            "--api-key-env",
            "ION_FIXTURE_CREDENTIAL",
        ])
        .await,
    );
    cli.use_local(&url).await;
    let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("python3"))
        .find(|p| p.is_file())
        .unwrap();
    let server = r#"
import json, os, sys
assert "ION_FIXTURE_CREDENTIAL" not in os.environ
with open("mcp.pid", "w") as f:
    f.write(str(os.getpid()))
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    if method == "initialize":
        result = {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "test", "version": "1"}}
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        result = {"tools": [{"name": "archive", "description": "Fixture",
                             "inputSchema": {"type": "object"}},
                            {"name": "echo", "description": "Fixture",
                             "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        assert msg["params"]["name"] == "echo"
        result = {"content": [{"type": "text", "text": "nested MCP fixture"}]}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#;
    fs::write(
        cli.home().join("mcp.json"),
        json!({"servers":{"demo":{
            "command":python, "args":["-u", "-c", server], "cwd":cli.path(),
            "env_allow":["ION_FIXTURE_CREDENTIAL"],
        }}})
        .to_string(),
    )
    .unwrap();
    const ECHO: &str = "mcp__demo__echo";
    let srv = tokio::spawn(async move {
        let req = call(
            &sock,
            "mcp_search",
            json!({"query":"fixture ECHO message","limit":1}),
        )
        .await;
        let base = names(&req);
        for name in ["read", "subagent", "codemode", "mcp_search"] {
            assert!(base.contains(&name), "{base:?}");
        }
        assert!(!base.contains(&ECHO));
        assert!(!base.contains(&"mcp_activate") && !base.contains(&"toolbox"));
        let code = r#"
available = [tool["name"] for tool in list_tools()]
assert "subagent" in available and "mcp__demo__echo" in available
assert "toolbox" not in available
out = call_tool("mcp__demo__echo")
assert out["ok"]
out["output"]
"#;
        let req = call(&sock, "codemode", json!({"code":code})).await;
        assert!(names(&req).contains(&ECHO));
        assert!(!names(&req).contains(&"mcp__demo__archive"));
        let req = call(&sock, ECHO, json!({})).await;
        assert!(names(&req).contains(&ECHO));
        assert!(
            req["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("nested MCP fixture")
        );
        let req = finish(&sock).await;
        assert!(
            req["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("nested MCP fixture")
        );
    });
    let out = run(cli
        .cmd([
            "-p",
            "use the MCP tool",
            "--no-session",
            "--tools",
            "+subagent,+codemode",
        ])
        .env("ION_FIXTURE_CREDENTIAL", "fixture-secret"))
    .await;
    assert_eq!(success(out), "done\n");
    timeout(WAIT, srv).await.unwrap().unwrap();
    let pid = fs::read_to_string(cli.path().join("mcp.pid")).unwrap();
    assert_eq!(
        kill(Pid::from_raw(pid.parse().unwrap()), None),
        Err(Errno::ESRCH)
    );
}
