use std::{io, net::Ipv4Addr};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

use super::*;

#[path = "print.rs"]
mod print;

#[path = "extensions.rs"]
mod extensions;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "terminal.rs"]
mod terminal;

pub(super) async fn request(sock: &TcpListener, events: &[Value]) -> Value {
    let (mut conn, _) = sock.accept().await.unwrap();
    let req = read_request(&mut conn).await;
    respond(&mut conn, events).await;
    req
}

pub(super) async fn read_request(conn: &mut tokio::net::TcpStream) -> Value {
    read_post(conn, "/v1/chat/completions").await
}

async fn read_post(conn: &mut tokio::net::TcpStream, path: &str) -> Value {
    let mut rx = BufReader::new(conn);
    let mut line = String::new();
    rx.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("POST {path} HTTP/1.1\r\n"));
    let mut n = None;
    loop {
        line.clear();
        assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(s) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            n = Some(s.trim().parse::<usize>().unwrap());
        }
        assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
    }
    let mut buf = vec![0; n.unwrap()];
    rx.read_exact(&mut buf).await.unwrap();
    serde_json::from_slice(&buf).unwrap()
}

async fn respond(conn: &mut tokio::net::TcpStream, events: &[Value]) {
    let mut body = String::new();
    for ev in events {
        body.push_str(&format!("data: {ev}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(resp.as_bytes()).await.unwrap();
}

fn usage(input: u64, output: u64, read: u64, write: u64) -> Value {
    json!({"choices":[], "usage":{
        "prompt_tokens":input, "completion_tokens":output,
        "prompt_tokens_details":{"cached_tokens":read,"cache_write_tokens":write}
    }})
}

pub(super) async fn listen() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

#[tokio::test]
async fn print_continue_reopens_the_latest_session_in_this_folder() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let out = cli.run(&["-c", "-p", "no history"]).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("No previous session in this folder"));
    assert_eq!(
        fs::read_dir(cli.home().join("sessions")).unwrap().count(),
        0
    );
    fs::create_dir(cli.path().join("other")).unwrap();
    let server = tokio::spawn(async move {
        let events = [
            json!({"choices":[{"index":0,"delta":{"content":"reply"}}]}),
            json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
        ];
        for _ in 0..3 {
            request(&sock, &events).await;
        }
        request(&sock, &events).await
    });
    for args in [
        &["-p", "older here"][..],
        &["-p", "latest here"],
        &["-p", "another folder", "--cwd", "other"],
        &["--continue", "-p", "follow-up"],
    ] {
        assert_eq!(success(cli.run(args).await).trim(), "reply");
    }
    let req = timeout(WAIT, server).await.unwrap().unwrap();
    let messages = req["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"], "latest here");
    assert_eq!(messages.last().unwrap()["content"], "follow-up");
    let n = fs::read_dir(cli.home().join("sessions"))
        .unwrap()
        .filter(|file| {
            file.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "db")
        })
        .count();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn killed_during_summary_leaves_one_recoverable_continuation() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let mut child = cli
        .cmd([
            "-p",
            "--session",
            "cut.db",
            "--tools",
            "+compact",
            "finish task",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    timeout(WAIT, async {
        request(&sock, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"c","function":{"name":"compact","arguments":r#"{"continue_after_compaction":true}"#}}
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
        let (mut conn, _) = sock.accept().await.unwrap();
        let summary = read_request(&mut conn).await;
        assert!(summary["messages"][0]["content"].as_str().unwrap().contains("Summarize"));
        child.kill().await.unwrap();
    }).await.unwrap();
    assert!(child.wait_with_output().await.unwrap().stdout.is_empty());

    let run = cli.run(&[
        "-p",
        "--session",
        "cut.db",
        "--tools",
        "+compact",
        "--recover-turn",
    ]);
    let events = [
        json!({"choices":[{"index":0,"delta":{"content":"finished"}}]}),
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    ];
    let (out, req) = timeout(WAIT, async { tokio::join!(run, request(&sock, &events)) })
        .await
        .unwrap();
    assert_eq!(success(out).trim(), "finished");
    assert!(req["messages"].to_string().contains("finish task"));
    assert!(
        success(
            cli.run(&[
                "-p",
                "--session",
                "cut.db",
                "--tools",
                "+compact",
                "--recover-turn"
            ])
            .await
        )
        .is_empty()
    );
}

#[tokio::test]
async fn output_limit_during_write_ends_after_one_request() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let args = json!({"path":"answer.txt", "content":"fixture"});
    let events = [
        json!({"choices":[{"delta":{"content":"partial","tool_calls":[
            {"index":0,"id":"w","function":{"name":"write","arguments":args.to_string()}}
        ]}}]}),
        json!({"choices":[{"finish_reason":"length"}]}),
    ];
    let out = timeout(WAIT, async {
        let mut run = std::pin::pin!(cli.run(&["-p", "write"]));
        tokio::select! {
            _ = request(&sock, &events) => {},
            out = &mut run => panic!("exited before request: {out:?}"),
        }
        tokio::select! {
            _ = sock.accept() => panic!("retried after explicit output limit"),
            out = run => out,
        }
    })
    .await
    .unwrap();
    assert!(!cli.path().join("answer.txt").exists());
    assert!(!out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "partial");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("output token limit"),
        "{out:?}"
    );
}

#[tokio::test]
async fn refusal_after_a_streamed_write_prevents_the_file_effect() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let server = async move {
        let args = json!({"path":"answer.txt", "content":"fixture"});
        request(&sock, &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"w",
                "function":{"name":"write","arguments":args.to_string()}}]}}]}),
            json!({"choices":[{"delta":{"refusal":"I cannot do that."},"finish_reason":"stop"}]}),
        ]).await;
    };
    let (out, ()) = timeout(WAIT, async {
        tokio::join!(cli.run(&["-p", "write"]), server)
    })
    .await
    .unwrap();
    assert!(!cli.path().join("answer.txt").exists());
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refusal"),
        "{out:?}"
    );
}

#[tokio::test]
async fn nested_edit_error_guides_a_retry_without_executing_the_bad_call() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let file = cli.path().join("answer.txt");
    let original = "original\r\nsecond\ntail";
    fs::write(&file, original).unwrap();
    let server = async {
        let edit = |id: &str, change: Value| {
            let args = json!({"path":"answer.txt", "edits":[change]});
            [
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":id,"function":{"name":"edit","arguments":args.to_string()}
                }]}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ]
        };
        request(
            &sock,
            &edit(
                "bad",
                json!({"old_value":"original","new_value":"private-value"}),
            ),
        )
        .await;
        let (mut conn, _) = sock.accept().await.unwrap();
        let req = read_request(&mut conn).await;
        let result = req["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(result["tool_call_id"], "bad");
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        let error = result["content"].as_str().unwrap();
        for field in ["/edits/0", "old_value", "new_value", "old_text", "new_text"] {
            assert!(error.contains(field), "{error}");
        }
        assert!(!error.contains("private-value"));
        respond(
            &mut conn,
            &edit(
                "fixed",
                json!({"old_text":"original\nsecond\n","new_text":"corrected\nupdated\n"}),
            ),
        )
        .await;
        request(
            &sock,
            &[
                json!({"choices":[{"index":0,"delta":{"content":"done"}}]}),
                json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
            ],
        )
        .await
    };
    let (out, req) = timeout(WAIT, async {
        tokio::join!(cli.run(&["-p", "edit"]), server)
    })
    .await
    .unwrap();
    success(out);
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        "corrected\r\nupdated\ntail"
    );
    let result = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["tool_call_id"], "fixed");
    assert!(result["content"].as_str().unwrap().contains("+corrected"));
}

#[tokio::test]
async fn edit_shorthand_is_validated_and_replayed_as_canonical_edits() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    fs::write(cli.path().join("answer.txt"), "one").unwrap();
    let server = async {
        let call = |i: usize, args: Value| {
            json!({
                "index":i, "id":format!("edit_{i}"),
                "function":{"name":"edit","arguments":args.to_string()}
            })
        };
        request(&sock, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                call(0, json!({"path":"answer.txt","oldText":"one","newText":"two"})),
                call(1, json!({"file_path":"answer.txt","edits":{"old_string":"two","new_string":"three"}})),
                call(2, json!({"path":"answer.txt","edits":json!([{"old_text":"three","new_text":"four"}]).to_string()})),
                call(3, json!({"path":"answer.txt","edits":[{"oldText":"four","newText":"five"}]})),
                call(4, json!({"path":"answer.txt","edits":[{"old_text":"five","new_text":"wrong"}],"old_text":"five","new_text":"ambiguous"})),
                call(5, json!({"path":"answer.txt","edits":[{"oldText":"five","new_string":"bad","new_text":"ambiguous"}]}))
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
        request(
            &sock,
            &[
                json!({"choices":[{"index":0,"delta":{"content":"done"}}]}),
                json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
            ],
        )
        .await
    };
    let (out, req) = timeout(WAIT, async {
        tokio::join!(cli.run(&["-p", "edit"]), server)
    })
    .await
    .unwrap();
    success(out);
    assert_eq!(
        fs::read_to_string(cli.path().join("answer.txt")).unwrap(),
        "five"
    );
    let calls = &req["messages"][2]["tool_calls"];
    for (i, (old, new)) in [
        ("one", "two"),
        ("two", "three"),
        ("three", "four"),
        ("four", "five"),
    ]
    .into_iter()
    .enumerate()
    {
        let result = &req["messages"][3 + i];
        assert_eq!(result["tool_call_id"], format!("edit_{i}"));
        let feedback = result["content"].as_str().unwrap();
        for expected in [
            "answer.txt",
            "@@ -1 +1 @@",
            &format!("-{old}"),
            &format!("+{new}"),
        ] {
            assert!(feedback.contains(expected), "{feedback}");
        }
        let args: Value =
            serde_json::from_str(calls[i]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(
            args,
            json!({"path":"answer.txt","edits":[{"old_text":old,"new_text":new}]})
        );
    }
    for i in [7, 8] {
        assert!(
            !req["messages"][i]["content"]
                .as_str()
                .unwrap()
                .contains("@@")
        );
    }
    let events = [
        json!({"choices":[{"index":0,"delta":{"content":"ok"}}]}),
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    ];
    let (out, reopened) = timeout(WAIT, async {
        tokio::join!(cli.run(&["-c", "-p", "check"]), request(&sock, &events))
    })
    .await
    .unwrap();
    success(out);
    for i in 3..7 {
        assert_eq!(
            reopened["messages"][i]["content"],
            req["messages"][i]["content"]
        );
    }
    assert_eq!(
        fs::read_to_string(cli.path().join("answer.txt")).unwrap(),
        "five"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn workspace_write_scopes_the_stock_catalog_and_real_effects() {
    let sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    let cwd = cli.path().join("workspace");
    fs::create_dir(&cwd).unwrap();
    let server = tokio::spawn(async move {
        let calls: Vec<_> = [
            ("write",json!({"path":"src/","content":"wrong"})),
            ("write",json!({"path":"src/file","content":"local"})),
            ("write",json!({"path":"../outside","content":"forbidden"})),
            ("bash",json!({"command":"echo allowed > shell-inside && echo denied > ../shell-outside","yield_ms":3000})),
            ("codemode",json!({"code":"call_tool('write', {'path':'nested','content':'ok'})\ncall_tool('write', {'path':'../nested-outside','content':'denied'})"})),
            ("read",json!({"path":"src/file"})),
        ].into_iter().enumerate().map(|(index,(name,args))|json!({
            "index":index,"id":format!("call-{index}"),"function":{"name":name,"arguments":args.to_string()}
        })).collect();
        let first = request(
            &sock,
            &[
                json!({"choices":[{"index":0,"delta":{"tool_calls":calls}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ],
        )
        .await;
        let second = request(
            &sock,
            &[
                json!({"choices":[{"index":0,"delta":{"content":"done"}}]}),
                json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
            ],
        )
        .await;
        (first, second)
    });
    success(
        cli.run(&[
            "--workspace-write",
            "--tools",
            "+grep,+find,+compact,+codemode",
            "--cwd",
            "workspace",
            "--model",
            "local/test",
            "-p",
            "check",
        ])
        .await,
    );
    let (first, second) = timeout(WAIT, server).await.unwrap().unwrap();
    let tools = first["tools"].as_array().unwrap();
    for name in [
        "bash", "write", "edit", "grep", "find", "read", "compact", "codemode",
    ] {
        assert!(
            tools.iter().any(|tool| tool["function"]["name"] == name),
            "{name}"
        );
    }
    assert_eq!(tools.len(), 8);
    assert!(
        first["messages"]
            .to_string()
            .contains("Workspace-write mode")
    );
    assert!(
        second["messages"]
            .to_string()
            .contains("write target outside workspace")
    );
    assert_eq!(fs::read_to_string(cwd.join("src/file")).unwrap(), "local");
    assert!(!cli.path().join("outside").exists());
    assert_eq!(fs::read(cwd.join("shell-inside")).unwrap(), b"allowed\n");
    assert!(!cli.path().join("shell-outside").exists());
    assert_eq!(fs::read_to_string(cwd.join("nested")).unwrap(), "ok");
    assert!(!cli.path().join("nested-outside").exists());
}

#[tokio::test]
async fn headless_sse_executes_coding_tools_and_inspects_saved_results() {
    let mut sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    cli.use_local(&url).await;
    success(cli.run(&["use", "openai", "unselected"]).await);
    let cwd = cli.path().join("workspace");
    let nested = cwd.join("src");
    fs::create_dir_all(cwd.join(".git")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    fs::write(cwd.join("AGENTS.md"), "workspace instructions").unwrap();
    fs::write(nested.join("AGENTS.override.md"), "nested instructions").unwrap();
    fs::write(nested.join("AGENTS.md"), "shadowed").unwrap();
    for json in [false, true] {
        let (db, tool, args) = if json {
            ("json.db", "read", json!({"path":"answer.txt"}))
        } else {
            (
                "text.db",
                "write",
                json!({"path":"answer.txt", "content":"fixture"}),
            )
        };
        let server = tokio::spawn(async move {
            let first = request(&sock, &[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"call_1","function":{"name":tool,"arguments":args.to_string()}}
                ]}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
                usage(17, 2, 3, 1),
            ]).await;
            let second = request(
                &sock,
                &[
                    json!({"choices":[{"index":0,"delta":{"content":"fixed"}}]}),
                    json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
                    usage(23, 5, 7, 2),
                ],
            )
            .await;
            (sock, first, second)
        });
        let mut cmd = cli.cmd([
            "--session",
            db,
            "--cwd",
            "workspace/src",
            "--tools",
            "+grep,+find,+compact,+codemode",
            "--model",
            "local/test",
            "-p",
            "fix",
        ]);
        if json {
            cmd.args(["--json", "--read-only"]);
        }
        let out = success(run(&mut cmd).await);
        let (reclaimed, first, second) = timeout(WAIT, server).await.unwrap().unwrap();
        sock = reclaimed;
        assert_eq!(first["model"], "test");
        assert!(!out.contains("nested instructions"));
        let system = first["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("expert coding assistant"));
        assert!(
            system.find("workspace instructions").unwrap()
                < system.find("nested instructions").unwrap()
        );
        assert!(!system.contains("shadowed"));
        assert_eq!(first["messages"][1]["content"], "fix");
        let tools = first["tools"].as_array().unwrap();
        assert_eq!(tools.len(), if json { 6 } else { 9 });
        assert!(!tools.iter().any(|t| t["function"]["name"] == "web_search"));
        assert_eq!(
            tools.iter().any(|t| t["function"]["name"] == "web_fetch"),
            !json
        );
        for name in ["find", "grep"] {
            let spec = tools
                .iter()
                .find(|v| v["function"]["name"] == name)
                .unwrap();
            assert_eq!(
                spec["function"]["parameters"]["properties"]["offset"]["minimum"],
                0
            );
        }
        assert_eq!(first["tools"], second["tools"]);
        let code = tools
            .iter()
            .find(|v| v["function"]["name"] == "codemode")
            .unwrap();
        let params = &code["function"]["parameters"];
        assert_eq!(params["required"], json!(["code"]));
        assert_eq!(params["properties"]["code"]["type"], "string");
        assert_eq!(params["properties"]["input"]["type"], "object");
        assert_eq!(params["additionalProperties"], false);
        assert!(tools.iter().any(|v| v["function"]["name"] == tool));
        let msg = second["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(msg["role"], "tool");
        assert!(
            msg["content"]
                .as_str()
                .unwrap()
                .contains(if json { "fixture" } else { "Wrote" })
        );
        assert_eq!(
            fs::read_to_string(nested.join("answer.txt")).unwrap(),
            "fixture"
        );
        if json {
            let notes: Vec<_> = out.lines().map(decode).collect();
            assert!(
                notes
                    .iter()
                    .any(|ev| ev["record"]["entry"]["msg"]["parts"] == json!([{"Text":"fixed"}]))
            );
            let done = notes.last().unwrap();
            assert_eq!(done["event"], "turn_settled");
            assert_eq!(done["type"], "done");
            assert_eq!(done["outcome"], "Completed");
            assert_eq!(
                done["usage"],
                json!({"input":40,"output":7,"cache_read":10,"cache_write":3})
            );
        } else {
            assert_eq!(out, "fixed\n");
        }
        let inspected = decode(&success(cli.run(&["inspect", db, "--json"]).await));
        assert_eq!(inspected["turns"], 1);
        assert!(!inspected.to_string().contains("nested instructions"));
        let entries = inspected["entries"].as_array().unwrap();
        let mark = entries
            .iter()
            .find(|r| r["entry"]["kind"] == "model_context")
            .unwrap();
        assert!(mark["entry"].get("change").is_none());
        assert_eq!(entries.last().unwrap()["seq"], inspected["rev"]);
        assert!(entries.iter().any(|r| {
            r["entry"]["kind"] == "tool_result"
                && r["entry"]["tool"] == tool
                && r["entry"]["status"] == "Ok"
        }));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn prompt_model_override_keeps_slashes_and_scrubs_configured_keys() {
    let sock = listen().await;
    let cli = Cli::new();
    let url = format!("http://{}/v1", sock.local_addr().unwrap());
    for (name, extra) in [
        ("anthropic/claude-sonnet-4", &[][..]),
        ("inactive", &["--api-key-env", "CUSTOM_ROUTE_KEY"][..]),
    ] {
        let mut args = vec!["use", "local", name, "--wire", "chat", "--endpoint", &url];
        args.extend_from_slice(extra);
        success(cli.run(&args).await);
    }
    let srv = tokio::spawn(async move {
        let args = json!({
            "command": "if [ -z \"${OPENAI_API_KEY+x}${CUSTOM_ROUTE_KEY+x}\" ]; then printf scrubbed; else printf inherited; fi"
        });
        let first = request(&sock, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"bash","arguments":args.to_string()}}
            ]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
        assert_eq!(first["model"], "anthropic/claude-sonnet-4");
        let second = request(
            &sock,
            &[
                json!({"choices":[{"index":0,"delta":{"content":"verified"}}]}),
                json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
            ],
        )
        .await;
        let result = second["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(result.contains("scrubbed"));
        assert!(!result.contains("inherited"));
    });
    let out = run(cli
        .cmd([
            "--no-session",
            "-p",
            "verify",
            "--model",
            "local/anthropic/claude-sonnet-4",
        ])
        .env("CUSTOM_ROUTE_KEY", "fixture-custom-key")
        .env("OPENAI_API_KEY", "fixture-openai-key"))
    .await;
    assert_eq!(success(out), "verified\n");
    timeout(WAIT, srv).await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn signal_reaps_running_shell_in_each_stdio_mode() {
    use rustix::{
        io::Errno,
        process::{Pid, Signal, kill_process, test_kill_process},
    };

    let mut sock = listen().await;
    let cli = Cli::new();
    cli.use_local(&format!("http://{}/v1", sock.local_addr().unwrap()))
        .await;
    for (mode, sig) in [
        ("print", Signal::INT),
        ("print", Signal::TERM),
        ("print", Signal::HUP),
        ("rpc", Signal::TERM),
        ("acp", Signal::TERM),
    ] {
        let server = tokio::spawn(async move {
            let args = json!({"command": "printf '%s' $$ > shell.pid; exec sleep 30"});
            request(&sock, &[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"call_1","function":{"name":"bash","arguments":args.to_string()}}
                ]}}]}),
                json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
            ]).await;
            sock
        });
        let name = format!("print-{}.db", sig.as_raw());
        let mut app = match mode {
            "print" => Pipe::spawn(
                &cli,
                &[
                    "-p",
                    "start",
                    "never admitted",
                    "--json",
                    "--session",
                    &name,
                ],
            ),
            "rpc" => Pipe::spawn(&cli, &["rpc", "--session", "rpc.db"]),
            _ => Pipe::spawn(&cli, &["acp"]),
        };
        let db = match mode {
            "print" => cli.path().join(&name),
            "rpc" => {
                app.send(&json!({
                    "id":"start","cmd":"submit","text":"x".repeat(128 * 1024)
                }))
                .await;
                cli.path().join("rpc.db")
            }
            _ => {
                app.request(json!({
                    "jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}
                }))
                .await;
                let new = app
                    .request(json!({
                        "jsonrpc":"2.0","id":2,"method":"session/new",
                        "params":{"cwd":cli.path(),"mcpServers":[]}
                    }))
                    .await;
                let id = new["result"]["sessionId"].as_str().unwrap();
                app.send(&json!({
                    "jsonrpc":"2.0","id":3,"method":"session/prompt",
                    "params":{"sessionId":id,"prompt":[{"type":"text","text":"x".repeat(128 * 1024)}]}
                })).await;
                cli.home().join("sessions").join(id).join("journal.db")
            }
        };
        let Pipe {
            mut child,
            tx,
            mut rx,
        } = app;
        let _open = if mode == "print" {
            drop(tx);
            None
        } else {
            Some(tx)
        };
        let marker = cli.path().join("shell.pid");
        let pid = timeout(WAIT, async {
            loop {
                if let Ok(s) = fs::read_to_string(&marker)
                    && let Ok(pid) = s.parse()
                {
                    break Pid::from_raw(pid).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        kill_process(
            Pid::from_raw(child.id().unwrap().try_into().unwrap()).unwrap(),
            sig,
        )
        .unwrap();
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(if mode == "print" {
                128 + sig.as_raw()
            } else {
                0
            })
        );
        assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        let path = db.to_str().unwrap();
        let journal = decode(&success(cli.run(&["inspect", path, "--json"]).await));
        assert_eq!(
            journal["entries"].as_array().unwrap().last().unwrap()["entry"]["outcome"],
            "Stopped"
        );
        if mode == "print" {
            assert_eq!(journal["turns"], 1);
            let mut buf = String::new();
            timeout(WAIT, rx.read_to_string(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let out = decode(buf.lines().last().unwrap());
            assert_eq!(out["event"], "turn_settled");
            assert_eq!(out["outcome"], "Stopped");
        }
        fs::remove_file(marker).unwrap();
        sock = timeout(WAIT, server).await.unwrap().unwrap();
    }
}
