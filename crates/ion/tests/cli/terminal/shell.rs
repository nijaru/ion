use ion_session::{Entry, Seq, SqliteHistory, TurnOutcome};

use super::{
    sessions::{request, say},
    *,
};

pub(super) async fn ended(h: &SqliteHistory, count: usize) {
    timeout(WAIT, async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        loop {
            if h.page(Seq(0), 64)
                .unwrap()
                .iter()
                .filter(|r| matches!(r.entry, Entry::TurnEnded { .. }))
                .count()
                == count
            {
                return;
            }
            poll.tick().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ephemeral_and_disabled_recall_leave_no_input_store() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    for flag in ["--no-session", "--inline"] {
        if flag == "--inline" {
            home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
                cfg.ui.input_history = false;
                Ok(())
            })
            .unwrap();
        }
        let mut tty = Pty::open(&mut cli.cmd([flag]));
        tty.ready().await;
        tty.send("/reload\r").await;
        tty.until("Reloaded configuration and resources").await;
        tty.send("!!echo NOT'RECORDED'\r").await;
        tty.until_visible("NOTRECORDED").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert!(!cli.home().join("input-history").exists());
    }
}

#[tokio::test]
async fn cycling_from_a_literal_paste_routes_the_typed_cut_only_to_the_shell() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("!!printf LOCAL_ONLY > result; echo SHELL_'DONE'\x15")
        .await;
    tty.send(&format!(
        "\x1b[200~!echo {}\x1b[201~\x15\x19",
        "x".repeat(1001)
    ))
    .await;
    tty.until_visible("Literal text").await;
    tty.send("\x1by").await;
    tty.until_frame("typed shell command", |s| {
        s.contains("!!printf LOCAL_ONLY") && !s.contains("Literal text")
    })
    .await;
    tty.send("\r").await;
    tty.until_visible("SHELL_DONE").await;
    assert_eq!(fs::read(cli.path().join("result")).unwrap(), b"LOCAL_ONLY");
    tty.send("next question\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "next question"
    );
    assert!(!req.to_string().contains("LOCAL_ONLY"));
    say(&mut conn, "checked").await;
    tty.until_idle("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn stopping_with_a_follow_up_keeps_the_unsent_shell_command_local() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("start\r").await;
    let (_pending, _) = request(&sock).await;
    tty.send("queued review\x1b[13;3u!!printf LOCAL_ONLY > result; echo SHELL_'DONE'")
        .await;
    tty.until_frame("queued above local command", |s| {
        s.contains("Follow-up: queued review") && s.contains("LOCAL_ONLY")
    })
    .await;
    tty.send("\x1b[27u").await;
    tty.until_idle("Turn stopped").await;
    let frame = tty.parser.screen().contents();
    assert!(
        frame.contains("LOCAL_ONLY") && !frame.contains("queued review"),
        "{frame}"
    );
    tty.send("\r").await;
    tty.until_visible("SHELL_DONE").await;
    assert_eq!(fs::read(cli.path().join("result")).unwrap(), b"LOCAL_ONLY");
    tty.send("\x1b[A\x1b[A").await;
    tty.until_visible("queued review").await;
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "queued review"
    );
    assert!(!req.to_string().contains("LOCAL_ONLY"));
    say(&mut conn, "checked").await;
    tty.until_idle("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn interrupted_paste_does_not_launch_a_partial_shell_command() {
    let cli = Cli::new();
    save(&cli, vec![route("shell", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("!!touch prefix\x1b[200~-lost\x03\x1b[201~\r")
        .await;
    tty.until_frame("paste rejected without dispatch", |s| {
        s.contains("Paste discarded") && s.contains("!!touch prefix")
    })
    .await;
    tty.send("\x1b[C\r-edited; echo RET'RIED'\r").await;
    tty.until_visible("RETRIED").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!cli.path().join("prefix").exists());
    assert!(cli.path().join("prefix-edited").exists());
}

#[tokio::test]
async fn escape_at_input_batch_boundary_prevents_shell_launch() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let db = cli.path().join("cancel.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    // Enter ends the input batch. Esc is already waiting in the same read.
    let name = "x".repeat(ion_tui::FrameScheduler::INPUT_BATCH - 1 - "!!touch ".len());
    let command = format!("!!touch {name}");
    tty.send(&format!("{command}\r\x1b[27u")).await;
    tty.until_visible("Shell command not run").await;
    tty.send("-edited\r").await;
    let history = SqliteHistory::open(&db).unwrap();
    ended(&history, 1).await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!cli.path().join(&name).exists());
    assert!(cli.path().join(format!("{name}-edited")).exists());
    assert_eq!(
        history
            .page(Seq(0), 64)
            .unwrap()
            .iter()
            .filter(|r| matches!(r.entry, Entry::OperatorStarted { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn reload_changes_recall_persistence_without_backfilling_private_input() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--inline"]));
    tty.ready().await;
    let set_history = |enabled| {
        home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
            cfg.ui.input_history = enabled;
            Ok(())
        })
        .unwrap();
    };
    for (enabled, marker) in [(true, "BEFORE"), (false, "PRIVATE"), (true, "AFTER")] {
        set_history(enabled);
        tty.send("/reload\r").await;
        tty.until("Reloaded configuration and resources").await;
        tty.send(&format!("!!echo {marker}'_DONE'\r")).await;
        tty.until_visible(&format!("{marker}_DONE")).await;
    }
    tty.send("\x12PRIVATE").await;
    tty.until_visible("Shell · !!echo PRIVATE").await;
    tty.send("\x03/quit\r").await;
    tty.done().await;
    let db = rusqlite::Connection::open_with_flags(
        cli.home().join("input-history/history.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let saved = db
        .prepare("SELECT text FROM inputs WHERE text LIKE '!!%' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(saved, ["!!echo BEFORE'_DONE'", "!!echo AFTER'_DONE'"]);
}

#[tokio::test]
async fn accepted_reload_keeps_submission_and_retries_unavailable_recall() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let mut seed = Pty::open(&mut cli.cmd(["--fullscreen"]));
    seed.ready().await;
    seed.send("!!echo saved-marker; echo SE'ED'\r").await;
    seed.until_visible("SEED").await;
    seed.send("/quit\r").await;
    seed.done().await;

    let dir = cli.home().join("input-history");
    let backup = cli.home().join("saved-history");
    fs::rename(&dir, &backup).unwrap();
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("history.db"), b"invalid database").unwrap();
    let set_history = |enabled| {
        home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
            cfg.ui.input_history = enabled;
            Ok(())
        })
        .unwrap();
    };
    set_history(false);
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen"]));
    tty.ready().await;
    set_history(true);
    tty.send("/reload\rafter-change\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "after-change"
    );
    say(&mut conn, "request accepted").await;
    tty.until_idle("request accepted").await;

    // Restore the original store. A failed open must not suppress this read.
    fs::remove_dir_all(&dir).unwrap();
    fs::rename(&backup, &dir).unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration and resources")
        .await;
    tty.send("\x12saved-marker").await;
    tty.until_visible("Shell · !!echo saved-marker").await;
    tty.send("\x03/quit\r").await;
    tty.done().await;
    let db = rusqlite::Connection::open_with_flags(
        dir.join("history.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM inputs WHERE text='after-change'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn fresh_session_recalls_workspace_input_without_running_it() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--inline"]));
    tty.ready().await;
    tty.send("!!echo recall-marker >> effects; echo FIN'ISHED'\r")
        .await;
    tty.until_visible("FINISHED").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let db = rusqlite::Connection::open_with_flags(
        cli.home().join("input-history/history.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        db.query_row("SELECT text FROM inputs", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "!!echo recall-marker >> effects; echo FIN'ISHED'"
    );

    let mut tty = Pty::open(&mut cli.cmd(["--inline"]));
    tty.ready().await;
    tty.send("\x1b[A").await;
    tty.until_visible("!!echo recall-marker").await;
    tty.send("\x03\x12recall-marker").await;
    tty.until_visible("Shell · !!echo recall-marker").await;
    tty.send("\r").await;
    tty.until_visible("!!echo recall-marker").await;
    // Split the repeat across reads, after the picker has handed back focus.
    tty.send("\r revised").await;
    tty.until_visible("!!echo recall-marker >> effects; echo FIN'ISHED' revised")
        .await;
    assert_eq!(
        fs::read_to_string(cli.path().join("effects")).unwrap(),
        "recall-marker\n"
    );
    tty.send("\x03/clear-history\r").await;
    tty.until_visible("Input history cleared").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(
        db.query_row("SELECT count(*) FROM inputs", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        std::fs::read_to_string(cli.path().join("effects")).unwrap(),
        "recall-marker\n"
    );
}

#[tokio::test]
async fn shell_context_and_local_output_survive_reopen_without_a_model_call() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
    let db = home.sessions().join("shell.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    let h = SqliteHistory::open(&db).unwrap();
    tty.send("!printf '%s%s\\n' MODEL_ VISIBLE; printf a >> effects\r")
        .await;
    tty.until("MODEL_VISIBLE").await;
    ended(&h, 1).await;
    // The journal can settle before the TUI has consumed TurnEnded. Start the
    // next command from a known idle surface, not from the provisional output.
    tty.send("/quit\r").await;
    let selector = format!("id:{}", h.header().unwrap().session.0);
    tty.until(&format!("ion --session {selector}")).await;
    tty.done().await;
    let mut tty = Pty::open(&mut cli.cmd(["--session", &selector]));
    tty.ready().await;
    tty.send("!!printf '%s%s\\n' PRIVATE_ FIXTURE; printf b >> effects\r")
        .await;
    tty.until("PRIVATE_FIXTURE").await;
    ended(&h, 2).await;
    tty.send("/quit\r").await;
    tty.done().await;
    let rev = h.rev().unwrap();
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"ab");
    let mut tty = Pty::open(&mut cli.cmd(["-c"]));
    tty.ready().await;
    tty.until("PRIVATE_FIXTURE").await;
    tty.send("/fork\r").await;
    tty.until("No user messages to fork from").await;
    tty.send("\x1b[A\x1b[A").await;
    tty.until("!!printf").await;
    tty.send("\x03\x1be").await;
    tty.until_visible("Command history").await;
    tty.send("\r").await;
    tty.until_frame("local command capture", |frame| {
        frame.contains("Output 1/1")
            && frame.contains("!!printf")
            && frame.contains("PRIVATE_FIXTURE")
    })
    .await;
    tty.send("\x1b[27u").await;
    tty.until_frame("command heads its own output", |frame| {
        frame.contains("History ·")
            && frame.contains("!!printf")
            && frame.contains("PRIVATE_FIXTURE")
            && !frame.contains("• Bash")
    })
    .await;
    tty.send("o").await;
    tty.until_visible("Output 1/1").await;
    tty.send("\x1b[27u\x1b[27u").await;
    tty.until("\x1b[?1049l").await;
    assert_eq!(h.rev().unwrap(), rev);
    tty.send("Review the completed check\r").await;
    let (mut conn, req) = request(&sock).await;
    let msgs = req["messages"].to_string();
    assert!(
        msgs.contains("Review the completed check") && msgs.contains("MODEL_VISIBLE"),
        "{msgs}"
    );
    assert!(!msgs.contains("PRIVATE_"), "{msgs}");
    say(&mut conn, "reviewed").await;
    tty.until("reviewed").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(fs::read(cli.path().join("effects")).unwrap(), b"ab");
}

#[tokio::test]
async fn switching_sessions_keeps_old_and_new_credentials_out_of_bash() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut model = route("first", sock.local_addr().unwrap());
    model.api_key_env = Some("OLD_CRED".into());
    save(&cli, vec![model.clone()]);
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--fullscreen"])
            .envs([("OLD_CRED", "synthetic-old"), ("NEW_CRED", "synthetic-new")]),
    );
    tty.ready().await;
    model.api_key_env = Some("NEW_CRED".into());
    save(&cli, vec![model]);
    tty.send("/new\rinspect environment\r").await;
    let (mut first, _, _) = crate::auth::request(&sock, "/v1/chat/completions").await;
    let args = json!({"command":r#"printf 'child:%s/%s' "${OLD_CRED-unset}" "${NEW_CRED-unset}""#});
    respond(&mut first, &[
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"probe","function":{"name":"bash","arguments":args.to_string()}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
    ]).await;
    let (mut conn, _, req) = crate::auth::request(&sock, "/v1/chat/completions").await;
    let req = decode(&req);
    let result = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("child:unset/unset"),
        "{result}"
    );
    say(&mut conn, "done").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn route_reload_scrubs_new_credentials_from_bash() {
    const ENV: &str = "ION_TEST_CANARY_CRED";
    let sock = listen().await;
    let addr = sock.local_addr().unwrap();
    for switch in [true, false] {
        let cli = Cli::new();
        let first = route("first", addr);
        save(&cli, vec![first.clone()]);
        let mut tty = Pty::open(cli.cmd(["--no-session"]).env(ENV, "fixture-only"));
        tty.ready().await;
        let mut selected = route(if switch { "second" } else { "first" }, addr);
        selected.api_key_env = Some(ENV.into());
        let model = selected.model.clone();
        if switch {
            let home = save(&cli, vec![first, selected]);
            tty.send("/model local/second\r").await;
            tty.until("Model: local/second").await;
            assert_eq!(active(&home).model, "first");
        } else {
            save(&cli, vec![selected]);
            tty.send("/new\r").await;
        }
        tty.send("check the child environment\r").await;
        let (mut conn, headers, req) = crate::auth::request(&sock, "/v1/chat/completions").await;
        assert_eq!(headers["authorization"], "Bearer fixture-only");
        assert_eq!(decode(&req)["model"], model);
        let args = json!({"command":format!("printf 'child:%s' \"${{{ENV}-absent}}\"")});
        respond(&mut conn, &[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"probe","function":{"name":"bash","arguments":args.to_string()}}]}}]}),
            json!({"choices":[{"index":0,"finish_reason":"tool_calls"}]}),
        ]).await;
        let (mut conn, _, req) = crate::auth::request(&sock, "/v1/chat/completions").await;
        let req = decode(&req);
        let result = req["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(result["role"], "tool");
        assert!(
            result["content"].as_str().unwrap().contains("child:absent"),
            "{result}"
        );
        say(&mut conn, "check complete").await;
        tty.until("check complete").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn partial_group_signal_reports_an_unknown_shell_outcome() {
    let cli = Cli::new();
    save(&cli, vec![route("shell", "127.0.0.1:1")]);
    // Seatbelt permits signalling the shell but not its child. Darwin still
    // returns success for the group signal. Bound the survivor even on panic.
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.args([
        "-p",
        "(version 1)(allow default)(deny signal (target others))(allow signal (target children))",
        env!("CARGO_BIN_EXE_ion"),
        "--session",
        "partial.db",
    ])
    .env_clear()
    .env("HOME", cli.user_home())
    .env("ION_HOME", cli.home())
    .env("PATH", "/bin:/usr/bin")
    .current_dir(cli.path())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let mut tty = Pty::open(&mut cmd);
    tty.ready().await;
    fs::write(
        cli.path().join("worker.sh"),
        "echo STILL_HERE
         for i in {1..100}; do
             if test -e release; then touch finished; exit; fi
             sleep 0.1
         done",
    )
    .unwrap();
    tty.send("!!/bin/bash worker.sh; wait\r").await;
    tty.until_visible("STILL_HERE").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Turn stopped").await;
    fs::write(cli.path().join("release"), "").unwrap();
    let frame = tty.parser.screen().contents();
    assert!(
        frame.contains("outcome unknown") && frame.contains("may still be running"),
        "{frame}"
    );
    let history = SqliteHistory::open(cli.path().join("partial.db")).unwrap();
    assert!(history.page(Seq(0), 16).unwrap().iter().any(|r| matches!(
        r.entry,
        Entry::ToolResult {
            status: ion_session::ToolStatus::Unknown,
            ..
        }
    )));
    tty.send("/quit\r").await;
    let status = timeout(WAIT, tty.child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(1));
    timeout(WAIT, async {
        while !cli.path().join("finished").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn supervised_exec_keeps_session_isolation_and_has_no_helper_children() {
    let cli = Cli::new();
    save(&cli, vec![route("shell", "127.0.0.1:1")]);
    fs::write(
        cli.path().join("probe.py"),
        r#"import os
assert os.getpid() == os.getsid(0) == os.getpgrp()
try:
    os.waitpid(-1, os.WNOHANG)
except ChildProcessError:
    print("DIRECT_TARGET")
    raise SystemExit(23)
raise AssertionError("command inherited another child")
"#,
    )
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--session", "guard.db"]));
    tty.ready().await;
    tty.send("!!exec python3 probe.py\r").await;
    tty.until_visible("DIRECT_TARGET").await;
    let history = SqliteHistory::open(cli.path().join("guard.db")).unwrap();
    ended(&history, 1).await;
    assert!(history.page(Seq(0), 16).unwrap().iter().any(|r| matches!(
        &r.entry, Entry::ToolResult { status: ion_session::ToolStatus::Error, model_view, .. }
        if model_view.contains("exit status: 23")
    )));
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn shell_follow_ups_require_a_successful_exit_even_for_private_commands() {
    for prefix in ["!", "!!"] {
        for code in [1, 0] {
            let sock = listen().await;
            let cli = Cli::new();
            save(&cli, vec![route("shell", sock.local_addr().unwrap())]);
            let mut tty = Pty::open(&mut cli.cmd(["--session", "shell.db"]));
            tty.ready().await;
            let command = format!(
                "{prefix}mkfifo gate; exec 3<>gate; echo RE'ADY'; read line <&3; echo RESULT; exit {code}\r"
            );
            tty.send(&command).await;
            tty.until_visible("READY").await;
            tty.send("next task\x1b[13;3uprivate draft").await;
            tty.until_frame("queued behind Bash", |frame| {
                frame.contains("1 queued") && frame.contains("private draft")
            })
            .await;
            // The shell opened its reader before READY. Fail rather than
            // blocking the test indefinitely if it has since exited.
            let gate = rustix::fs::open(
                cli.path().join("gate"),
                OFlags::WRONLY | OFlags::NONBLOCK,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            File::from(gate).write_all(b"go\n").unwrap();
            if code == 0 {
                let (mut conn, req) = request(&sock).await;
                let messages = req["messages"].to_string();
                assert!(messages.contains("next task") && !messages.contains("private draft"));
                assert_eq!(messages.contains("RESULT"), prefix == "!");
                say(&mut conn, "finished").await;
                tty.until_idle("finished").await;
            } else {
                tokio::select! {
                    _ = tty.until_frame("failed prerequisite", |frame| {
                        frame.contains("Queued prompt restored") && frame.contains("next task") && frame.contains("private draft")
                    }) => (),
                    (_, req) = request(&sock) => panic!("sent after failed command: {}", req["messages"]),
                }
            }
            assert!(tty.parser.screen().contents().contains("private draft"));
            tty.send("\x03/quit\r").await;
            tty.done().await;
            let history = SqliteHistory::open(cli.path().join("shell.db")).unwrap();
            let rows = history.page(Seq(0), 32).unwrap();
            assert_eq!(
                rows.iter()
                    .filter(|r| matches!(r.entry, Entry::TurnStarted { .. }))
                    .count(),
                usize::from(code == 0)
            );
            assert!(rows.iter().any(|r| {
                matches!(r.entry, Entry::ToolResult { status, .. } if status.is_error() == (code != 0))
            }));
        }
    }
}

#[tokio::test]
async fn short_pane_keeps_the_stop_result_and_editable_draft() {
    for mode in ["--fullscreen", "--inline"] {
        let cli = Cli::new();
        save(&cli, vec![route("shell", "127.0.0.1:1")]);
        fs::write(cli.path().join("AGENTS.md"), [0xff]).unwrap();
        let db = cli.path().join("stop.db");
        let mut tty = Pty::sized(
            &mut cli.cmd([mode, "--session", db.to_str().unwrap()]),
            None,
            26,
            8,
        );
        tty.ready().await;
        tty.send("!!mkfifo gate; echo RE'ADY'; read line < gate; touch late\r")
            .await;
        tty.until_visible("READY").await;
        tty.send("!touch refused\r").await;
        tty.until_frame("busy command refused", |frame| {
            frame.contains("Running Bash")
                && frame.contains("Not run · still busy")
                && frame.contains("!touch refused")
        })
        .await;
        tty.send("\x1b[27u").await;
        tty.until_idle("Turn stopped").await;
        let frame = tty.parser.screen().contents();
        assert!(
            frame.contains("AGENTS.md: invalid") && frame.contains("!touch refused"),
            "{frame}"
        );
        tty.send("-edited").await;
        tty.until_visible("!touch refused-edited").await;
        tty.send("\x03/quit\r").await;
        tty.done().await;
        let history = SqliteHistory::open(&db).unwrap();
        let records = history.page(Seq(0), 16).unwrap();
        assert!(matches!(
            records.last().unwrap().entry,
            Entry::TurnEnded {
                outcome: TurnOutcome::Stopped,
                ..
            }
        ));
        assert!(!cli.path().join("late").exists());
        assert!(!cli.path().join("refused").exists());
    }
}

#[tokio::test]
async fn shell_works_without_a_model_and_stop_joins_before_settling() {
    let cli = Cli::new();
    let db = cli.path().join("no-model.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.reply_cursor().await;
    tty.until("Providers").await;
    tty.send("\x1b[27u!!echo $$ > owner; printf '%s%s\\n' SHELL_ RUNNING; exec sleep 30\r")
        .await;
    tty.until_visible("SHELL_RUNNING").await;
    let frame = tty.parser.screen().contents();
    assert_eq!(frame.matches("exec sleep 30").count(), 1, "{frame}");
    assert!(frame.contains("Running Bash"), "{frame}");
    assert!(!frame.contains("• Bash"), "{frame}");
    let pid = fs::read_to_string(cli.path().join("owner")).unwrap();
    let pid = pid.trim().parse::<u32>().unwrap();
    assert_ne!(pid, 0);
    let running = || {
        std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(running());
    tty.send("!touch refused\r").await;
    tty.until_visible("Not run · still busy").await;
    tty.send("\x1b[27u").await;
    // Ctrl+C clears the refused draft only after the task has settled.
    tty.until_idle("Turn stopped").await;
    assert!(!running());
    assert!(!cli.path().join("refused").exists());
    let h = SqliteHistory::open(&db).unwrap();
    let records = h.page(Seq(0), 16).unwrap();
    assert!(matches!(
        records.last().unwrap().entry,
        Entry::TurnEnded {
            outcome: TurnOutcome::Stopped,
            ..
        }
    ));
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r.entry, Entry::OperatorStarted { .. }))
            .count(),
        1
    );
    tty.send("\x03/quit\r").await;
    tty.done().await;
}
