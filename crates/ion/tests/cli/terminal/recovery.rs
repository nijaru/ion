use ion_agent::{Runtime, ScriptedProvider};
use ion_ai::{ModelId, ModelRef, ProviderId, Response, StopReason};
use ion_session::{
    Entry, Event, Journal, OperatorCall, Seq, SqliteHistory, SqliteJournal, ToolStatus,
    TurnMachine, WallMs,
};

use super::{
    sessions::{request, say},
    *,
};

pub(super) async fn lost_operator(
    cli: &Cli,
    home: &IonHome,
    prior_prompt: bool,
) -> (PathBuf, ModelRef) {
    let model = ModelRef {
        provider: ProviderId("local".into()),
        model: ModelId("a".into()),
    };
    let mut route = home
        .load()
        .unwrap()
        .route("local", "a")
        .unwrap_or_else(|| route("a", "127.0.0.1:1"));
    route.api_key_env = None;
    let rt = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: vec![],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }])
        .at(ion_harness::routes::bind(home, &route).unwrap().0.as_ref()),
        model.clone(),
    )
    .cwd(cli.path())
    .tools(ion_harness::tools())
    .build()
    .unwrap();
    let path = home.sessions().join("operator.db");
    let s = rt.open_or_create(&path).await.unwrap();
    if prior_prompt {
        s.prompt("first turn on A").await.unwrap();
    }
    s.close().await.unwrap();
    let mut db = SqliteJournal::open_existing(&path).unwrap();
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Operator {
            call: OperatorCall {
                tool: "bash".into(),
                args: json!({"command":"printf x >> effects"}),
                include_in_context: false,
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(2),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    drop(db);
    // The command took effect, but its observation never reached the WAL.
    let marker = cli.path().join("effects");
    fs::write(&marker, "x").unwrap();
    (path, model)
}

#[tokio::test]
async fn nested_failures_survive_compaction_inspection_and_terminal_reopen() {
    use ion_agent::{CompactOutcome, ContentPart, ToolContext, ToolSpec, fn_tool};
    use std::sync::Arc;

    let cli = Cli::new();
    let home = save(&cli, vec![route("a", "127.0.0.1:1")]);
    let db = home.sessions().join("nested.db");
    let path = db.to_str().unwrap();
    let spec = |name: &str| ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    };
    let mut tools = ion_harness::tools();
    tools.push(Arc::new(fn_tool(
        spec("root"),
        |_: Value, ctx: ToolContext| async move { ctx.invoke_tool("helper", json!({})).await },
    )));
    tools.push(Arc::new(fn_tool(
        spec("helper"),
        |_: Value, ctx: ToolContext| async move {
            ctx.invoke_tool("bash", json!({"command":"printf a >> effects; exit 1"}))
                .await?;
            ctx.invoke_tool("bash", json!({"command":"printf b >> effects"}))
                .await
        },
    )));
    let response = |part, stop| Response {
        parts: vec![part],
        stop,
        usage: None,
        response_id: None,
    };
    let rt = Runtime::builder(
        ScriptedProvider::new([
            response(
                ContentPart::ToolCall {
                    id: "1".into(),
                    name: "root".into(),
                    args: json!({}),
                    replay: None,
                },
                StopReason::ToolUse,
            ),
            response(ContentPart::Text("finished".into()), StopReason::EndTurn),
            response(ContentPart::Text("summary".into()), StopReason::EndTurn),
        ])
        .at(ion_harness::routes::bind(&home, &route("a", "127.0.0.1:1"))
            .unwrap()
            .0
            .as_ref()),
        ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("a".into()),
        },
    )
    .cwd(cli.path())
    .tools(tools)
    .build()
    .unwrap();
    let s = rt.open_or_create(&db).await.unwrap();
    s.prompt("run").await.unwrap();
    assert_eq!(s.compact(None).await.unwrap(), CompactOutcome::Compacted);
    s.close().await.unwrap();

    let mut tty = Pty::open(&mut cli.cmd(["--session", path]));
    tty.ready().await;
    let doc = decode(&success(cli.run(&["inspect", path, "--json"]).await));
    let observed: Vec<_> = doc["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["entry"])
        .filter(|e| e["kind"] == "child_tool_observed")
        .map(|e| e["status"].as_str().unwrap())
        .collect();
    assert_eq!(observed, ["Error", "Ok", "Ok"]);
    tty.until_visible("Compaction · summarized").await;
    let frame = tty.parser.screen().contents();
    for expected in [
        "3 calls · 1 failed",
        "Bash printf a >> effects; exit 1 · error",
        "Bash printf b >> effects",
    ] {
        assert!(frame.contains(expected), "{frame}");
    }
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"ab");
}

#[tokio::test]
async fn short_pane_keeps_the_recovery_action_and_no_rerun_guarantee() {
    for mode in ["--inline", "--fullscreen"] {
        let cli = Cli::new();
        let home = save(&cli, vec![]);
        let (path, _) = lost_operator(&cli, &home, false).await;
        fs::write(cli.path().join("AGENTS.md"), [0xff]).unwrap();
        let mut tty = Pty::sized(
            &mut cli.cmd([mode, "--session", path.to_str().unwrap()]),
            None,
            24,
            5,
        );
        tty.reply_cursor().await;
        tty.until_frame("recovery action and warning", |s| {
            s.contains("/recover · no rerun") && s.contains("AGENTS.md: invalid")
        })
        .await;
        tty.send("/recover\r").await;
        let history = SqliteHistory::open(&path).unwrap();
        settled(&history).await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"x");
    }
}

#[tokio::test]
async fn interrupted_first_command_reopens_without_a_provider_picker() {
    let cli = Cli::new();
    let home = save(&cli, vec![]);
    let (path, _) = lost_operator(&cli, &home, false).await;
    let history = SqliteHistory::open(&path).unwrap();
    assert!(history.reopen_state().unwrap().model.is_none());
    let mut tty = Pty::open(&mut cli.cmd(["--session", path.to_str().unwrap()]));
    tty.reply_cursor().await;
    tty.until_visible("Command interrupted").await;
    tty.send("/recover\r").await;
    tty.until_idle("outcome unknown").await;
    settled(&history).await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(fs::read_to_string(cli.path().join("effects")).unwrap(), "x");
}

#[tokio::test]
async fn picker_recovers_an_interrupted_operator_offline_without_rerunning_it() {
    let cli = Cli::new();
    let mut saved = route("a", "127.0.0.1:1");
    saved.api_key_env = Some("ION_MISSING_FIXTURE_CRED".into());
    let home = save(&cli, vec![route("b", "127.0.0.1:1"), saved]);
    let (path, _) = lost_operator(&cli, &home, true).await;
    let history = SqliteHistory::open(&path).unwrap();
    let before = history.rev().unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["-r"]));
    tty.reply_cursor().await;
    tty.until_visible("first turn on A").await;
    tty.send("\r").await;
    tty.until_visible("/recover").await;
    let frame = tty.parser.screen().contents();
    assert!(!frame.contains("run /login to recover"), "{frame}");
    assert!(frame.contains("without rerunning it"), "{frame}");
    assert_eq!(history.rev().unwrap(), before);

    tty.send("/recover\r").await;
    tty.until_idle("outcome unknown").await;
    settled(&history).await;
    tty.send("/quit\r").await;
    tty.done().await;
    let after = history.rev().unwrap();

    let mut tty = Pty::open(&mut cli.cmd(["--session", path.to_str().unwrap()]));
    tty.reply_cursor().await;
    tty.until_visible("outcome unknown").await;
    tty.send("\x0f").await;
    tty.until_frame("expanded recovery", |frame| {
        frame.contains("Tool output expanded") && frame.contains("outcome unknown")
    })
    .await;
    let frame = tty.parser.screen().contents();
    assert_eq!(frame.matches("printf x >> effects").count(), 1, "{frame}");
    assert!(frame.contains("outcome unknown"), "{frame}");
    tty.send("\x0f/quit\r").await;
    tty.done().await;
    assert_eq!(history.rev().unwrap(), after);
    assert_eq!(fs::read_to_string(cli.path().join("effects")).unwrap(), "x");
}

#[tokio::test]
async fn operator_recovery_keeps_the_previous_model_even_without_credentials() {
    let sock = listen().await;
    for offline in [false, true] {
        let cli = Cli::new();
        let addr = sock.local_addr().unwrap();
        let mut a = route("a", addr);
        let mut b = route("b", addr);
        let home = save(&cli, vec![a.clone()]);
        let (path, model) = lost_operator(&cli, &home, true).await;
        let marker = cli.path().join("effects");
        if offline {
            a.api_key_env = Some("ION_MISSING_FIXTURE_CRED".into());
            b.api_key_env = Some("ION_MISSING_DEFAULT_CRED".into());
        }
        save(&cli, vec![b.clone(), a.clone()]);
        let db = path.to_str().unwrap();
        let mut cmd = cli.cmd(["--session", db, "--recover-turn", "-p"]);
        if !offline {
            cmd.args(["--json", "dependent prompt", "another prompt"]);
        }
        let out = tokio::select! {
            out = run(&mut cmd) => out,
            (_, req) = request(&sock) => panic!("unknown command released a prompt: {}", req["messages"]),
        };
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("outcome unknown"), "{err}");
        if !offline {
            let text = String::from_utf8(out.stdout).unwrap();
            let done = decode(text.lines().last().unwrap());
            assert_eq!(done["event"], "turn_settled");
            assert_eq!(done["outcome"], "Completed");
            assert_eq!(done["operator_status"], "Unknown");
            assert!(!text.contains("dependent prompt"));
        }
        let h = SqliteHistory::open(&path).unwrap();
        assert!(h.unfinished_turn().unwrap().is_none());
        assert_eq!(h.reopen_state().unwrap().model, Some(model));
        assert_eq!(
            h.page(Seq(0), 64)
                .unwrap()
                .iter()
                .filter(|r| matches!(
                    r.entry,
                    Entry::ToolResult {
                        status: ToolStatus::Unknown,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert_eq!(fs::read_to_string(&marker).unwrap(), "x");
        let rev = h.rev().unwrap();
        if offline {
            let out = cli
                .run(&["--session", path.to_str().unwrap(), "-p", "next"])
                .await;
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("ION_MISSING_FIXTURE_CRED"));
            a.api_key_env = None;
            save(&cli, vec![b, a]);
        }
        success(
            cli.run(&["--session", path.to_str().unwrap(), "--recover-turn", "-p"])
                .await,
        );
        assert_eq!(h.rev().unwrap(), rev);
        // A deliberate fresh submission is independent of the lost command.
        let args = ["--session", db, "-p", "next prompt"];
        let (out, ()) = tokio::join!(cli.run(&args), async {
            let (mut conn, req) = request(&sock).await;
            assert_eq!(req["model"], "a");
            assert!(!req["messages"].to_string().contains("dependent prompt"));
            say(&mut conn, "still A").await;
        });
        assert!(success(out).contains("still A"));
        assert_eq!(fs::read_to_string(marker).unwrap(), "x");
    }
}

#[tokio::test]
async fn killed_while_streaming_recovers_committed_steering_but_not_an_unsent_follow_up() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("local-model", sock.local_addr().unwrap())]);
    let path = home.sessions().join("steering.db");
    let args = ["--session", path.to_str().unwrap()];
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    tty.send("original task\r").await;
    let (mut first_conn, first) = request(&sock).await;
    assert_eq!(sessions::conversation(&first), [("user", "original task")]);
    tty.send("correction\rlater task\x1b\r").await;
    tty.until_visible("Steer: correction").await;
    say(&mut first_conn, "first reply").await;
    let (mut pending, second) = request(&sock).await;
    let prefix = [
        ("user", "original task"),
        ("assistant", "first reply"),
        ("user", "correction"),
    ];
    assert_eq!(sessions::conversation(&second), prefix);

    use tokio::io::AsyncWriteExt;
    let delta = json!({"choices":[{"index":0,"delta":{"content":"unfinished reply"}}]});
    pending.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").as_bytes()).await.unwrap();
    tty.until_visible("unfinished reply").await;

    tty.send("unclaimed\r").await;
    tty.until_frame("only new drafts are editable", |s| {
        s.contains("Alt+↑ restore unsent")
            && s.contains("Steer: unclaimed")
            && !s.contains("Steer: correction")
            && s.contains("Follow-up: later task")
    })
    .await;
    let history = SqliteHistory::open(&path).unwrap();
    let rev = history.rev().unwrap();
    assert_eq!(
        history
            .page(Seq(0), 32)
            .unwrap()
            .iter()
            .filter(|r| matches!(r.entry, Entry::SteerAdmitted { .. }))
            .count(),
        1
    );
    tty.child.kill().await.unwrap();
    drop((tty, pending));

    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.reply_cursor().await;
    tty.until("/recover").await;
    assert_eq!(history.rev().unwrap(), rev);
    tty.send("/recover\r").await;
    let (mut conn, recovered) = request(&sock).await;
    assert_eq!(sessions::conversation(&recovered), prefix);
    say(&mut conn, "recovered answer").await;
    tty.until_idle("recovered answer").await;
    tty.send("check history\r").await;
    let (mut conn, next) = request(&sock).await;
    assert_eq!(
        sessions::conversation(&next),
        [
            ("user", "original task"),
            ("assistant", "first reply"),
            ("user", "correction"),
            ("assistant", "recovered answer"),
            ("user", "check history")
        ]
    );
    say(&mut conn, "done checking").await;
    tty.until_idle("done checking").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(history.unfinished_turn().unwrap().is_none());
}

async fn pause(cli: &Cli, sock: &TcpListener) -> PathBuf {
    let home = save(cli, vec![route("a", sock.local_addr().unwrap())]);
    mcp::configure(cli, &home);
    let path = home.sessions().join("paused.db");
    let mut child = cli
        .cmd([
            "--session",
            path.to_str().unwrap(),
            "-p",
            "discover fixture",
        ])
        .spawn()
        .unwrap();
    timeout(WAIT, mcp::activate(sock)).await.unwrap();
    let (pending, req) = request(sock).await;
    assert!(req["tools"].to_string().contains(mcp::ECHO));
    child.kill().await.unwrap();
    drop(pending);
    path
}

#[tokio::test]
async fn paused_mcp_catalog_is_restored_only_on_explicit_recovery() {
    let sock = listen().await;
    let cli = Cli::new();
    let path = pause(&cli, &sock).await;
    let file = path.to_str().unwrap();
    let schema = cli.path().join("schema");
    fs::remove_file(&schema).unwrap();
    let h = SqliteHistory::open(&path).unwrap();
    let rev = h.rev().unwrap();
    let starts = || fs::read_to_string(cli.path().join("starts")).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", file]));
    tty.reply_cursor().await;
    tty.until("/recover").await;
    tty.send("\x0f").await;
    tty.until_visible("Tool output expanded").await;
    assert_eq!(h.rev().unwrap(), rev);
    assert_eq!(starts(), "x");
    tty.send("\x0f").await;
    tty.until_visible("Tool output collapsed").await;
    tty.send("/recover\r").await;
    tty.until("disconnected before replying").await;
    assert_eq!(starts(), "xx");
    assert_eq!(h.rev().unwrap(), rev);
    fs::write(&schema, r#"{"type":"object","additionalProperties":false}"#).unwrap();
    tty.send("/recover\r").await;
    tty.until_visible("Resume refused: authority mismatch")
        .await;
    tty.send("\x0f").await;
    tty.until_frame("disclosure preserves recovery failure", |s| {
        s.contains("Tool output expanded")
            && s.contains("Resume refused: authority mismatch")
            && s.contains("/recover")
    })
    .await;
    assert_eq!(starts(), "xxx");
    assert_eq!(h.rev().unwrap(), rev);
    tty.send("/quit\r").await;
    tty.done().await;
    let args = ["--session", file, "--recover-turn", "-p"];
    let refused = cli.run(&args).await;
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        error.contains("original model, endpoint, tools and permissions"),
        "{error}"
    );
    assert_eq!(h.rev().unwrap(), rev);
    fs::write(&schema, mcp::SCHEMA).unwrap();
    let (out, ()) = tokio::join!(cli.run(&args), async {
        let req = extensions::call(&sock, mcp::ECHO, json!({})).await;
        assert!(req["tools"].to_string().contains(mcp::ECHO));
        let (mut conn, next) = request(&sock).await;
        assert_eq!(next["tools"], req["tools"]);
        assert!(next["messages"].to_string().contains("MCP call completed"));
        say(&mut conn, "recovered").await;
    });
    assert_eq!(success(out), "recovered\n");
    assert_eq!(starts(), "xxxxx");
    assert!(h.unfinished_turn().unwrap().is_none());
}

async fn stop_during_discovery(terminal: bool) {
    use rustix::{
        io::Errno,
        process::{Pid, Signal, kill_process, test_kill_process},
    };

    let sock = listen().await;
    let cli = Cli::new();
    let path = pause(&cli, &sock).await;
    let file = path.to_str().unwrap();
    let h = SqliteHistory::open(&path).unwrap();
    let rev = h.rev().unwrap();
    fs::write(cli.path().join("hold-list"), "").unwrap();
    let pid = if terminal {
        let mut tty = Pty::open(&mut cli.cmd(["--session", file]));
        tty.reply_cursor().await;
        tty.until("/recover").await;
        tty.send("/recover\r").await;
        let pid = mcp::entered(&cli, "list").await;
        tty.send("\x1b[27u").await;
        tty.until("Recovery cancelled; turn remains paused").await;
        assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        tty.send("/quit\r").await;
        tty.done().await;
        pid
    } else {
        let child = cli
            .cmd(["--session", file, "--recover-turn", "-p"])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let pid = mcp::entered(&cli, "list").await;
        kill_process(
            Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap(),
            Signal::TERM,
        )
        .unwrap();
        let out = timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status.code(), Some(143));
        pid
    };
    assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
    assert_eq!(h.rev().unwrap(), rev);
    assert!(h.unfinished_turn().unwrap().is_some());
    assert!(
        timeout(Duration::from_millis(50), sock.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn headless_stop_joins_slow_mcp_recovery_without_resuming() {
    stop_during_discovery(false).await;
}

#[tokio::test]
async fn terminal_escape_joins_slow_mcp_recovery_without_resuming() {
    stop_during_discovery(true).await;
}
