use super::*;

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
    assert!(String::from_utf8_lossy(&out.stderr).contains("no active route"));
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
        (&["--no-tools", "--code-mode"], "cannot be used with"),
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
    let old = cli.path().join("existing.db");
    fs::write(&old, "existing bytes").unwrap();
    empty(cli.run(&["--session", "existing.db", "-p", ""]).await);
    assert_eq!(fs::read_to_string(old).unwrap(), "existing bytes");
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

#[tokio::test]
async fn doctor_reports_default_and_configured_compaction() {
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let txt = success(cli.run(&["doctor"]).await);
    assert!(txt.contains("auto compaction: enabled"));
    assert!(txt.contains("compaction hints: disabled"));
    let path = cli.home().join("config.json");
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["compaction"] =
        json!({"enabled":false,"hints":true,"model":"local/test","context_window":12000});
    fs::write(path, cfg.to_string()).unwrap();
    let txt = success(cli.run(&["doctor"]).await);
    assert!(txt.contains("auto compaction: disabled"));
    assert!(txt.contains("compaction hints: enabled"));
    assert!(txt.contains("compaction model: local/test"));
    let out = decode(&success(cli.run(&["doctor", "--json"]).await));
    assert_eq!(out["compaction"]["enabled"], false);
    assert_eq!(out["compaction"]["hints"], true);
    assert_eq!(out["compaction"]["model"], "local/test");
    assert_eq!(out["compaction"]["context_window"], 12000);
}

#[tokio::test]
async fn config_shows_defaults_and_saved_settings_without_credentials() {
    let cli = Cli::new();
    let path = cli.home().join("config.json");
    let out = decode(&success(cli.run(&["config", "--json"]).await));
    assert_eq!(out["path"], json!(path));
    assert_eq!(out["saved"], false);
    assert!(out["active"].is_null());
    assert_eq!(out["ui"]["show_thinking"], false);
    assert_eq!(out["compaction"]["enabled"], true);
    assert!(!path.exists());

    cli.use_local("http://127.0.0.1:1/v1").await;
    let mut cfg = decode(&fs::read_to_string(&path).unwrap());
    cfg["active"]["endpoint"] = json!("http://localhost/v1?token=endpoint-secret");
    cfg["active"]["api_key_env"] = json!("FIXTURE_KEY");
    cfg["ui"]["show_thinking"] = json!(true);
    cfg["compaction"]["enabled"] = json!(false);
    fs::write(&path, cfg.to_string()).unwrap();
    for args in [&["config"][..], &["config", "--json"]] {
        let out = success(run(cli.cmd(args).env("FIXTURE_KEY", "credential-secret")).await);
        assert!(!out.contains("secret") && !out.contains("FIXTURE_KEY"));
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
    use nix::{
        errno::Errno,
        fcntl::{FcntlArg, OFlag, fcntl},
        pty::{Winsize, openpty},
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::io::{self, Read};

    let size = Winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = match openpty(&size, None) {
        Ok(pty) => pty,
        Err(Errno::EPERM | Errno::EACCES) if std::env::var_os("CI").is_none() => {
            eprintln!("PTY unavailable");
            return;
        }
        Err(err) => panic!("openpty failed: {err}"),
    };
    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;

    let mut master = fs::File::from(pty.master);
    fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
    let mut cmd = cli.cmd(["--session", "tty.db", "hello from the terminal"]);
    if piped {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::from(pty.slave.try_clone().unwrap()));
    }
    let mut child = cmd
        .stdout(Stdio::from(pty.slave))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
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
        kill(
            Pid::from_raw(child.id().unwrap().try_into().unwrap()),
            Signal::SIGTERM,
        )
        .unwrap();
        assert_eq!(child.wait().await.unwrap().code(), Some(143));
    })
    .await
    .unwrap();
    let db = ion_core::SqliteJournal::open_existing(cli.path().join("tty.db")).unwrap();
    use ion_core::{Entry, Journal};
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
    assert_eq!(input.parts, [ion_wire::ContentPart::Text(expected.into())]);
}

#[cfg(unix)]
#[tokio::test]
async fn pipe_and_positional_input_commit_before_provider_work() {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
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
        kill(
            Pid::from_raw(child.id().unwrap().try_into().unwrap()),
            Signal::SIGTERM,
        )
        .unwrap();
        timeout(WAIT, child.wait()).await.unwrap().unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tty_continuity_and_settings_use_the_saved_config() {
    use ion_runtime::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_wire::{Response, StopReason};
    use nix::{
        fcntl::{FcntlArg, OFlag, fcntl},
        pty::{Winsize, openpty},
    };
    use std::io::{self, Read, Write};

    async fn seen(master: &mut fs::File, child: &mut Child, needle: &str) {
        let mut buf = Vec::new();
        timeout(WAIT, async {
            loop {
                let mut bytes = [0; 4096];
                match master.read(&mut bytes) {
                    Ok(n) => buf.extend_from_slice(&bytes[..n]),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => panic!("PTY read: {err}"),
                }
                if String::from_utf8_lossy(&buf).contains(needle) {
                    break;
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "looking for {needle:?}: {}",
                    String::from_utf8_lossy(&buf)
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("looking for {needle:?}: {}", String::from_utf8_lossy(&buf)));
    }

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let size = Winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let spawn = |flag| {
        let pty = openpty(&size, None).unwrap();
        let master = fs::File::from(pty.master);
        fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
        let child = cli
            .cmd([flag])
            .stdin(Stdio::from(pty.slave.try_clone().unwrap()))
            .stdout(Stdio::from(pty.slave))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        (master, child)
    };
    let (mut master, mut child) = spawn("-c");
    seen(
        &mut master,
        &mut child,
        "No previous session in this folder; started a new session",
    )
    .await;
    master.write_all(b"/settings\r").unwrap();
    seen(&mut master, &mut child, "Settings (1/6)").await;
    master.write_all(b" \x1b[B\x1b[Dcache hit").unwrap();
    seen(&mut master, &mut child, "Show latest prompt cache hit rate").await;
    master.write_all(b"\r\x14\x03/quit\r").unwrap();
    let out = timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    success(out);
    let cfg = decode(&fs::read_to_string(cli.home().join("config.json")).unwrap());
    assert_eq!(cfg["ui"]["show_thinking"], true);
    assert_eq!(cfg["ui"]["show_cache_hit"], true);
    assert_eq!(cfg["ui"]["group_tools"], false);
    assert_eq!(cfg["ui"]["inline_diffs"], false);

    let other = cli.path().join("other");
    fs::create_dir(&other).unwrap();
    for (cwd, sample) in [
        (cli.path(), "saved here"),
        (other.as_path(), "saved elsewhere"),
    ] {
        let rt = Runtime::builder(
            ScriptedProvider::new([Response {
                parts: Vec::new(),
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            }]),
            ModelRef {
                provider: ProviderId("local".into()),
                model: ModelId("test".into()),
            },
        )
        .cwd(cwd)
        .build()
        .unwrap();
        let s = rt
            .open_or_create(cli.home().join("sessions").join(format!("{sample}.db")))
            .await
            .unwrap();
        s.prompt(sample).await.unwrap();
        s.close().await.unwrap();
    }
    let (mut master, mut child) = spawn("--continue");
    seen(&mut master, &mut child, "saved here").await;
    master.write_all(b"/quit\r").unwrap();
    success(
        timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap(),
    );

    for flag in ["-r", "--resume"] {
        let (mut master, mut child) = spawn(flag);
        seen(&mut master, &mut child, "saved here").await;
        master.write_all(b"\t").unwrap();
        seen(&mut master, &mut child, "saved elsewhere").await;
        master.write_all(b"\x03/quit\r").unwrap();
        success(
            timeout(WAIT, child.wait_with_output())
                .await
                .unwrap()
                .unwrap(),
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tty_warns_when_saved_session_workspace_differs() {
    use ion_runtime::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_wire::{Response, StopReason};
    use nix::{
        fcntl::{FcntlArg, OFlag, fcntl},
        pty::{Winsize, openpty},
    };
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

    let size = Winsize {
        ws_row: 24,
        ws_col: 320,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(&size, None).unwrap();
    let mut master = fs::File::from(pty.master);
    fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
    let mut child = cli
        .cmd(["--session", "workspace.db", "--cwd"])
        .arg(&cwd)
        .stdin(Stdio::from(pty.slave.try_clone().unwrap()))
        .stdout(Stdio::from(pty.slave))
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
