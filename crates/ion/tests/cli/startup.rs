use super::*;

#[cfg(unix)]
#[tokio::test]
async fn json_stdout_does_not_disable_terminal_stderr_filtering() {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
    };

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let args = [
        "--json",
        "-p",
        "hi",
        "--compaction-model",
        "missing/\x1b[31mmodel\x1b[0m",
    ];
    let (master, slave) = crate::pty::pair(100, 30).unwrap();
    fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
    let out = cli
        .cmd(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(slave.try_clone().unwrap())
        .spawn()
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let mut line = String::new();
    BufReader::new(master).read_line(&mut line).unwrap();
    assert!(line.contains("unknown route missing/model"), "{line:?}");
    assert!(!line.contains('\x1b'));
}

#[tokio::test]
async fn sessions_is_not_an_implicit_prompt() {
    let cli = Cli::new();
    for args in [
        &["sessions"][..],
        &["sessions", "--json"],
        &["--json", "sessions"],
    ] {
        let out = cli.run(args).await;
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(
            err.contains("ion --resume") && err.contains("ion -- sessions"),
            "{err}"
        );
        assert!(out.stdout.is_empty());
    }
    assert!(!cli.home().join("sessions").exists());
}

#[tokio::test]
async fn startup_failures_leave_session_storage_untouched() {
    let cli = Cli::new();
    let sessions = cli.home().join("sessions");
    let empty = |out: Output| {
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("non-empty prompt"));
    };
    for args in [&["-p"][..], &["-p", ""], &["-p", "one", "  "]] {
        empty(cli.run(args).await);
    }
    assert!(!sessions.exists());
    let out = cli.run(&["-p", "valid prompt"]).await;
    assert!(String::from_utf8_lossy(&out.stderr).contains("no active model"));
    assert!(!sessions.exists());
    let out = cli.run(&["-c", "-p", "valid prompt"]).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("No previous session"),
        "{out:?}"
    );
    assert!(!sessions.exists());

    success(cli.run(&["use", "openai", "fixture"]).await);
    let out = cli.run(&["-p", "valid prompt"]).await;
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing credential"));
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 0);

    cli.use_local("http://127.0.0.1:1/v1").await;
    fs::write(cli.path().join("huge.txt"), vec![b'x'; 256 * 1024 + 1]).unwrap();
    for (extra, why) in [
        (&["--tools", "+invalid"][..], "tool unavailable"),
        (
            &["--read-only", "--tools", "bash"],
            "unavailable in read-only mode",
        ),
        (&["--no-tools", "--tools", "read"], "cannot be used with"),
        (&["--compaction-model", "missing/model"], "unknown route"),
        (&["--system-prompt", "huge.txt"], "exceeds 262144 bytes"),
        (&["--cwd", "missing"], "No such file"),
        (&["--recover-turn", "--session", "missing.db"], "journal"),
    ] {
        let mut args = vec!["-p", "valid prompt"];
        args.extend_from_slice(extra);
        let out = cli.run(&args).await;
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(why),
            "{out:?}"
        );
        assert_eq!(fs::read_dir(&sessions).unwrap().count(), 0);
        assert!(!cli.path().join("missing.db").exists());
    }
    let mcp = cli.home().join("mcp.json");
    fs::write(&mcp, "{\n  \"private-value\": 1\n}").unwrap();
    let out = cli.run(&["-p", "valid prompt"]).await;
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("{}: invalid MCP configuration", mcp.display())),
        "{err}"
    );
    assert!(err.contains("line 2"), "{err}");
    assert!(!err.contains("private-value"));
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 0);

    let old = cli.path().join("existing.db");
    fs::write(&old, "existing bytes").unwrap();
    empty(cli.run(&["--session", "existing.db", "-p", ""]).await);
    assert_eq!(fs::read_to_string(old).unwrap(), "existing bytes");
}

#[tokio::test]
async fn compaction_does_not_guess_a_route_from_a_partial_or_proxy_id() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "retired/summary"}));
    fs::write(&path, cfg.to_string()).unwrap();

    for (spec, why) in [
        ("retired/summary", "unknown route retired/summary"),
        ("summ", "PROVIDER/MODEL"),
    ] {
        let out = cli.run(&["rpc", "--compaction-model", spec]).await;
        assert!(!out.status.success(), "{spec}: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(why), "{err}");
    }
    success(
        cli.run(&[
            "rpc",
            "--no-session",
            "--compaction-model",
            "local/retired/summary",
        ])
        .await,
    );
}

#[tokio::test]
async fn switching_defaults_preserves_connection_order_and_edits() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["endpoint"] = json!("http://127.0.0.1:2/v1");
    let local = &cfg["providers"][0];
    fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
    for _ in 0..2 {
        success(cli.run(&["use", "openai", "other"]).await);
        let away = decode(&fs::read_to_string(&path).unwrap());
        assert_eq!(away["default_model"], "openai/other");
        assert_eq!(away["providers"].as_array().unwrap().len(), 2);
        assert_eq!(&away["providers"][0], local);
        assert_eq!(away["providers"][1]["id"], "openai");
        success(cli.run(&["use", "local", "test"]).await);
        let saved = decode(&fs::read_to_string(&path).unwrap());
        assert_eq!(saved["default_model"], "local/test");
        assert_eq!(saved["providers"], away["providers"]);
        let models = decode(&success(cli.run(&["models", "--json"]).await));
        assert_eq!(models["routes"].as_array().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn timeout_covers_waiting_for_stdin_before_session_creation() {
    let cli = Cli::new();
    let mut app = cli
        .cmd(["-p", "follow-up", "--timeout", "1"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _open = app.stdin.take().unwrap();
    let out = timeout(WAIT, app.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("print mode timed out after 1s"));
    assert!(!cli.home().exists());
}

#[cfg(unix)]
#[tokio::test]
async fn config_filters_terminal_controls_only_in_human_fields() {
    let cli = Cli::new();
    let home = cli.path().join("ion-\x1b[31mhome\x1b[0m");
    fs::create_dir(&home).unwrap();
    let path = home.join("config.json");
    let cfg = json!({
        "worktree": {"dir": "trees\x1b]0;hidden\x07"},
        "enabled_models": ["lab/\u{9b}2J*", "other\nmodel"],
    });
    fs::write(&path, cfg.to_string()).unwrap();
    let report = success(run(cli.cmd(["config"]).env("ION_HOME", &home)).await);
    assert!(!report.contains(['\x1b', '\u{9b}', '\x07']));
    assert!(report.contains("ion-home/config.json"));
    assert!(report.contains("Directory: trees\n"));
    assert!(report.contains("Model cycle: lab/*, other model\n"));
    let raw = decode(&success(
        run(cli.cmd(["config", "--json"]).env("ION_HOME", &home)).await,
    ));
    assert_eq!(raw["path"], json!(path));
    assert_eq!(raw["worktree"]["dir"], cfg["worktree"]["dir"]);
    assert_eq!(raw["enabled_models"], cfg["enabled_models"]);
}

#[tokio::test]
async fn config_distinguishes_search_routes_from_local_availability() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["search"] = json!({"providers":["parallel/fast", {"provider":"exa/lite", "credential":"EXA_WORK_API_KEY"}, "native"]});
    fs::write(&path, cfg.to_string()).unwrap();
    let report = async |json: bool, available: bool| {
        let mut cmd = cli.cmd(["config"]);
        cmd.env_remove("EXA_WORK_API_KEY");
        if json {
            cmd.arg("--json");
        }
        if available {
            cmd.env("EXA_WORK_API_KEY", "exa-secret")
                .env("PARALLEL_API_KEY", "parallel-secret")
                .env("OPENAI_API_KEY", "openai-secret");
        }
        let output = success(run(&mut cmd).await);
        assert!(!output.contains("secret"));
        output
    };
    for (available, suffix, status) in [
        (true, "", "ready"),
        (false, " (missing credential)", "missing credential"),
    ] {
        let out = decode(&report(true, available).await);
        assert_eq!(out["search"], cfg["search"]);
        let search = &out["effective"]["search"];
        assert_eq!(search["installed"], available);
        assert_eq!(search["selected"], true);
        assert_eq!(
            search["state"],
            if available {
                "On · Parallel Fast"
            } else {
                "Unavailable"
            }
        );
        assert_eq!(
            out["effective"]["tools"]
                .as_array()
                .unwrap()
                .contains(&json!("web_search")),
            available
        );
        assert_eq!(search["routes"][0]["status"], status);
        assert_eq!(search["routes"][1]["status"], status);
        assert_eq!(search["routes"][2]["status"], "local unsupported");
        let text = report(false, available).await;
        assert!(text.contains(&format!("Search providers: Parallel Fast{suffix} → Exa Lite [EXA_WORK_API_KEY]{suffix} → Native (local unsupported)\n")), "{text}");
    }
    success(cli.run(&["use", "openai", "fixture"]).await);
    for (available, suffix, status) in [
        (true, "", "ready"),
        (false, " (missing credential)", "missing credential"),
    ] {
        let out = decode(&report(true, available).await);
        assert_eq!(out["search"], cfg["search"]);
        assert_eq!(
            out["effective"]["search"]["routes"][2]["provider"],
            "openai"
        );
        assert_eq!(out["effective"]["search"]["routes"][2]["status"], status);
        assert!(
            report(false, available)
                .await
                .contains(&format!("→ Native (OpenAI){suffix}\n"))
        );
    }
}

#[tokio::test]
async fn explicit_search_keys_enable_local_models_without_enabling_native() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    for (id, key, label) in [
        ("openai", "OPENAI_API_KEY", "OpenAI"),
        ("deepseek", "DEEPSEEK_API_KEY", "DeepSeek"),
        ("brave", "BRAVE_API_KEY", "Brave"),
    ] {
        cfg["search"] = json!({"providers":["native",id]});
        fs::write(&path, cfg.to_string()).unwrap();
        let out = decode(&success(
            run(cli.cmd(["config", "--json"]).env(key, "fixture-secret")).await,
        ));
        let status = &out["effective"]["search"];
        assert_eq!(status["installed"], true);
        assert_eq!(status["state"], format!("On · {label}"));
        assert_eq!(status["routes"][0]["status"], "local unsupported");
        assert_eq!(
            status["routes"][1],
            json!({"provider":id,"label":label,"status":"ready","billing":"metered"})
        );
        let missing = decode(&success(cli.run(&["config", "--json"]).await));
        assert_eq!(missing["effective"]["search"]["installed"], false);
    }
}

#[tokio::test]
async fn config_shows_defaults_and_saved_settings_without_credentials() {
    let cli = Cli::new();
    let path = cli.home().join("config.json");
    let out = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(out["path"], json!(path));
    assert_eq!(out["saved"], false);
    assert!(out["active"].is_null());
    assert_eq!(out["search"], json!({"providers":["native"]}));
    assert_eq!(out["effective"]["search"]["state"], "Unavailable");
    assert_eq!(
        out["effective"]["search"]["routes"][0]["status"],
        "no active model"
    );
    assert_eq!(out["ui"]["show_thinking"], false);
    assert_eq!(out["ui"]["group_tools"], true);
    assert_eq!(out["ui"]["inline_diffs"], false);
    let report = success(cli.run(&["config"]).await);
    assert!(
        report.contains("Input history: on") && report.contains("Inline diffs: off"),
        "{report}"
    );
    assert!(report.contains("Search providers: Native (no active model)\n"));
    assert_eq!(out["compaction"]["enabled"], true);
    assert!(!path.exists());

    cli.use_local("http://127.0.0.1:1/v1").await;
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["providers"][0]["endpoint"] = json!("http://localhost/v1?token=endpoint-secret");
    cfg["providers"][0]["api_key_env"] = json!("FIXTURE_KEY");
    cfg["ui"]["show_thinking"] = json!(true);
    cfg["compaction"]["enabled"] = json!(false);
    fs::write(&path, cfg.to_string()).unwrap();
    for args in [&["config"][..], &["config", "--json"]] {
        let out = success(run(cli.cmd(args).env("FIXTURE_KEY", "credential-secret")).await);
        assert!(!out.contains("secret") && !out.contains("FIXTURE_KEY"));
        assert!(
            out.contains("config.json: providers[0].models[0]:")
                && out.contains("query or fragment"),
            "{out}"
        );
        assert!(out.contains("local/test"));
        if args.len() == 2 {
            let cfg = decode(&out);
            assert_eq!(cfg["saved"], true);
            assert_eq!(cfg["ui"]["show_thinking"], true);
            assert_eq!(cfg["compaction"]["enabled"], false);
        } else {
            assert!(out.contains("Auto-compaction: disabled"));
            assert!(out.contains("Show thinking: on"));
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tty_submits_the_initial_prompt_and_joins_on_sigterm() {
    tty_prompt(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn tty_prepends_piped_stdin_to_the_initial_prompt() {
    tty_prompt(true).await;
}

#[cfg(unix)]
async fn tty_prompt(piped: bool) {
    use rustix::{
        fs::{OFlags, fcntl_getfl, fcntl_setfl},
        io::Errno,
        process::{Pid, Signal, kill_process},
    };
    use std::io::{self, Read};

    let (mut master, slave) = match crate::pty::pair(100, 30) {
        Ok(pty) => pty,
        Err(Errno::PERM | Errno::ACCESS) if std::env::var_os("CI").is_none() => {
            eprintln!("PTY unavailable");
            return;
        }
        Err(err) => panic!("openpty failed: {err}"),
    };
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;

    fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
    let mut cmd = cli.cmd(["--session", "tty.db", "hello from the terminal"]);
    if piped {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(slave.try_clone().unwrap());
    }
    let mut child = cmd.stdout(slave).stderr(Stdio::piped()).spawn().unwrap();
    if piped {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"context from pipe\n").await.unwrap();
    }
    let mut screen = Vec::new();
    timeout(WAIT, async {
        loop {
            let mut buf = [0; 4096];
            match master.read(&mut buf) {
                Ok(n) => screen.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("TTY read: {err}"),
            }
            let rendered = String::from_utf8_lossy(&screen);
            if rendered.contains("\x1b[?2004h")
                && rendered.contains("hello from the terminal")
                && (!piped || rendered.contains("context from pipe"))
            {
                break;
            }
            if let Some(status) = child.try_wait().unwrap() {
                let out = child.wait_with_output().await.unwrap();
                panic!(
                    "TTY exited with {status}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        kill_process(
            Pid::from_raw(child.id().unwrap().try_into().unwrap()).unwrap(),
            Signal::TERM,
        )
        .unwrap();
        assert_eq!(child.wait().await.unwrap().code(), Some(143));
    })
    .await
    .unwrap();
    let db = ion_session::SqliteJournal::open_existing(cli.path().join("tty.db")).unwrap();
    use ion_session::{Entry, Journal};
    assert!(db.head().unwrap().active.is_none());
    let records = db.all_records().unwrap();
    let input = records
        .iter()
        .find_map(|r| match &r.entry {
            Entry::TurnStarted { input, .. } => Some(input),
            _ => None,
        })
        .unwrap();
    let expected = if piped {
        "context from pipe\n\nhello from the terminal"
    } else {
        "hello from the terminal"
    };
    assert_eq!(input.parts, [ion_ai::ContentPart::Text(expected.into())]);
}

#[cfg(unix)]
#[tokio::test]
async fn pipe_and_positional_input_commit_before_provider_work() {
    use rustix::process::{Pid, Signal, kill_process};
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    for (args, input, expected) in [
        (&["-p", "--json"][..], "piped only\n", "piped only"),
        (&["-p", "--json", "review"], "diff\n", "diff\n\nreview"),
        (&["--json", "--", "-literal"], "", "-literal"),
    ] {
        let Pipe {
            mut child,
            mut tx,
            mut rx,
        } = Pipe::spawn(&cli, args);
        tx.write_all(input.as_bytes()).await.unwrap();
        drop(tx);
        let mut line = String::new();
        timeout(WAIT, rx.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let row = decode(&line);
        let start = &row["record"]["entry"];
        assert_eq!(start["kind"], "turn_started");
        assert_eq!(start["input"]["parts"], json!([{"Text": expected}]));
        kill_process(
            Pid::from_raw(child.id().unwrap().try_into().unwrap()).unwrap(),
            Signal::TERM,
        )
        .unwrap();
        timeout(WAIT, child.wait()).await.unwrap().unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tty_warns_when_saved_session_workspace_differs() {
    use ion_agent::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_ai::{Response, StopReason};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::io::{self, Read, Write};

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let old = cli.path().join("original");
    let cwd = cli.path().join("current");
    fs::create_dir(&old).unwrap();
    fs::create_dir(&cwd).unwrap();
    let old = old.canonicalize().unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let path = cli.path().join("workspace.db");
    let runtime = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: Vec::new(),
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }]),
        ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("fixture".into()),
        },
    )
    .cwd(&old)
    .build()
    .unwrap();
    let s = runtime.open_or_create(&path).await.unwrap();
    s.prompt("previous prompt").await.unwrap();
    s.close().await.unwrap();

    let (mut master, slave) = crate::pty::pair(320, 24).unwrap();
    fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
    let mut child = cli
        .cmd(["--session", "workspace.db", "--cwd"])
        .arg(&cwd)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let warning = format!(
        "Session last used {}; active workspace is {}",
        old.display(),
        cwd.display()
    );
    timeout(WAIT, async {
        let mut rendered = Vec::new();
        while !String::from_utf8_lossy(&rendered).contains(&warning) {
            let mut buf = [0; 4096];
            match master.read(&mut buf) {
                Ok(n) => rendered.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("TTY read: {err}"),
            }
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        master.write_all(b"\x04").unwrap();
        let output = child.wait_with_output();
        tokio::pin!(output);
        let out = loop {
            tokio::select! {
                out = &mut output => break out.unwrap(),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    // The warning can arrive before the rest of the wide dock has drained.
                    let _ = master.read(&mut [0; 4096]);
                }
            }
        };
        assert!(out.status.success(), "{out:?}");
    })
    .await
    .unwrap();
}
