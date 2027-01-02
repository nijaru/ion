use ion_agent::{HttpProvider, Runtime, ScriptedProvider, SystemClock};
use ion_ai::{ContentPart, Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason};
use ion_session::{Clock, Event, Journal, SqliteHistory, SqliteJournal, TurnMachine, WallMs};

use super::*;

#[path = "sessions/pressure.rs"]
mod pressure;

pub(super) async fn request(sock: &TcpListener) -> (tokio::net::TcpStream, Value) {
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    (conn, req)
}

pub(super) async fn say(conn: &mut tokio::net::TcpStream, text: &str) {
    respond(
        conn,
        &[
            json!({"choices":[{"index":0,"delta":{"content":text}}]}),
            json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
        ],
    )
    .await;
}

#[tokio::test]
async fn reload_does_not_widen_saved_access_and_overrides_are_temporary() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    success(cli.run(&["access", "read-only"]).await);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    success(cli.run(&["access", "full-access"]).await);
    fs::write(cli.home().join("mcp.json"), "not valid JSON").unwrap();
    tty.send("/reload\r").await;
    tty.until("Reloaded configuration and resources").await;
    tty.until_visible("read-only").await;
    tty.send("/session\r").await;
    tty.until_visible("Execution: Read only").await;
    tty.send("\x1b[27ucheck access\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_read_only_tools(&req);
    say(&mut conn, "checked").await;
    tty.until_idle("checked").await;
    tty.send("/quit\r").await;
    tty.done().await;
    fs::remove_file(cli.home().join("mcp.json")).unwrap();
    success(cli.run(&["access", "read-only"]).await);
    for (flag, badge, detail) in [
        ("--full-access", "full-access", "Full access"),
        ("--workspace-write", "workspace-write", "Workspace write"),
    ] {
        let mut tty = Pty::open(&mut cli.cmd(["--no-session", flag]));
        tty.ready().await;
        tty.until_visible(badge).await;
        tty.send("/session\r").await;
        tty.until_visible(&format!("Execution: {detail}")).await;
        tty.send("\x1b[27u/quit\r").await;
        tty.done().await;
    }
    assert_eq!(
        decode(&success(cli.run(&["access", "--json"]).await))["access"],
        "read-only"
    );
}

#[tokio::test]
async fn worktree_root_fallback_is_visible_before_input() {
    let cli = Cli::new();
    let repo = crate::worktree::repo(cli.path());
    fs::create_dir(repo.join("untracked")).unwrap();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--cwd", "repo/untracked", "--worktree"]));
    tty.ready().await;
    tty.until_visible("using worktree root").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn worktree_completion_honors_git_local_excludes() {
    let cli = Cli::new();
    let repo = crate::worktree::repo(cli.path());
    fs::write(repo.join(".git/info/exclude"), "/fixture-local.txt\n").unwrap();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--cwd", "repo", "--worktree"]));
    tty.ready().await;
    tty.send("!!touch fixture-'local.txt' fixture-'public.txt' && git check-ignore -q fixture-'local.txt' && echo GIT'IGNORED'\r").await;
    tty.until_visible("GITIGNORED").await;
    tty.send("inspect @fixture").await;
    tty.until_visible("fixture-public.txt").await;
    let frame = tty.parser.screen().contents();
    assert!(!frame.contains("fixture-local.txt"), "{frame}");
    tty.send("\x1b[27u\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn new_session_uses_reloaded_worktree_settings_without_moving_the_source() {
    let cli = Cli::new();
    let repo = crate::worktree::repo(cli.path()).canonicalize().unwrap();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--cwd", "repo", "--session", "source.db"]));
    tty.ready().await;
    let parent = cli.path().canonicalize().unwrap().join("managed");
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.worktree.enabled = true;
        cfg.worktree.dir = Some(parent.clone());
        cfg.ui.input_history = false;
        Ok(())
    })
    .unwrap();
    tty.send("/reload\r").await;
    tty.until("Reloaded configuration and resources").await;
    tty.send("!!echo SOURCE'ONLY'\r").await;
    tty.until_idle("SOURCEONLY").await;
    tty.send("/new\r\x12").await;
    tty.until_visible("Prompt history").await;
    let frame = tty.parser.screen().contents();
    assert!(frame.contains("No prompts yet"), "{frame}");
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;

    let workspace = |path: &Path| {
        let db = SqliteHistory::open(path).unwrap();
        PathBuf::from(db.header().unwrap().workspace.unwrap())
    };
    assert_eq!(workspace(&cli.path().join("source.db")), repo);
    let child = fs::read_dir(home.sessions())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .unwrap();
    let cwd = workspace(&child);
    assert_eq!(cwd.parent(), Some(parent.as_path()));
    assert!(cwd.join("seed.txt").is_file());
}

#[tokio::test]
async fn failed_creation_preflights_before_publishing_a_branch_or_worktree() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "source.db"]));
    tty.ready().await;
    let config = home.path().join("config.json");
    let saved = fs::read(&config).unwrap();
    fs::write(&config, "{").unwrap();
    tty.send("/clone\r").await;
    tty.until("config.json").await;

    fs::write(&config, saved).unwrap();
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.worktree.enabled = true;
        Ok(())
    })
    .unwrap();
    fs::remove_dir(home.sessions()).unwrap(); // The failed clone must leave it empty.
    fs::write(home.sessions(), "keep").unwrap();
    tty.send("/new\r").await;
    tty.until_visible("File exists").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!home.path().join("worktrees").exists());
    assert_eq!(fs::read(home.sessions()).unwrap(), b"keep");
    SqliteHistory::open(cli.path().join("source.db")).unwrap();
}

#[tokio::test]
async fn startup_picker_does_not_create_a_journal_or_worktree() {
    let cli = Cli::new();
    let repo = crate::worktree::repo(cli.path());
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    fs::create_dir_all(home.sessions()).unwrap();
    seeded(
        &repo,
        &home.sessions(),
        "saved",
        "find this session",
        "saved answer",
        SystemClock::default(),
    )
    .await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.worktree.enabled = true;
        Ok(())
    })
    .unwrap();
    for select in [false, true] {
        let mut tty = Pty::open(&mut cli.cmd(["--cwd", "repo", "-r"]));
        tty.ready().await;
        assert!(!cli.home().join("worktrees").exists());
        tty.until_visible("find this session").await;
        let header = concat!("ion v", env!("CARGO_PKG_VERSION"));
        if select {
            tty.send("\r").await;
            tty.until_visible("saved answer").await;
            let frame = tty.parser.screen().contents();
            assert_eq!(frame.matches(header).count(), 1, "{frame}");
            tty.send("/quit\r").await;
        } else {
            let frame = tty.parser.screen().contents();
            assert!(!frame.contains(header), "{frame}");
            tty.send("\x03/new\r").await;
        }
        tty.done().await;
        assert_eq!(
            fs::read_dir(home.sessions())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "db"))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn inline_session_headers_separate_content_not_empty_sessions() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    let header = concat!("ion v", env!("CARGO_PKG_VERSION"));
    for (count, answer) in [(1, "first answer"), (2, "second answer")] {
        if count == 2 {
            tty.send("/new\r").await;
            tty.until_visible("Discard memory-only conversation?").await;
            tty.send("\x1b[B\r").await;
        }
        tty.send("/new\r/new\rhello\r").await;
        let (mut conn, _) = request(&sock).await;
        say(&mut conn, answer).await;
        tty.until_idle(answer).await;
        let frame = tty.parser.screen().contents();
        assert_eq!(frame.matches(header).count(), count, "{frame}");
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn reload_keeps_literal_prompts_literal_and_rejects_missing_prompt_files() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let path = cli.path().join("extra.txt");
    fs::write(&path, "original-extra").unwrap();
    let mut tty = Pty::open(&mut cli.cmd([
        "--no-session",
        "--system-prompt",
        "literal-base",
        "--append-system-prompt",
        "extra.txt",
    ]));
    tty.ready().await;
    fs::write(cli.path().join("literal-base"), "unexpected-file-content").unwrap();
    fs::write(&path, "updated-extra").unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration and resources")
        .await;
    tty.send("first\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("literal-base") && !messages.contains("unexpected-file-content"),
        "{messages}"
    );
    assert!(messages.contains("updated-extra"), "{messages}");
    say(&mut conn, "received").await;
    tty.until_idle("received").await;

    fs::remove_file(&path).unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("extra.txt").await;
    tty.send("/new\r").await;
    tty.until_visible("Discard memory-only conversation?").await;
    tty.send("\x1b[B\rsecond\r").await;
    let (mut conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    assert!(
        messages.contains("literal-base") && messages.contains("updated-extra"),
        "{messages}"
    );
    assert!(
        !messages.contains("extra.txt") && !messages.contains("unexpected-file-content"),
        "{messages}"
    );
    say(&mut conn, "done").await;
    tty.until_idle("done").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn new_session_keeps_reloaded_prompt_files() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let write = |version: &str| {
        fs::write(cli.path().join("base.txt"), format!("base-{version}")).unwrap();
        fs::write(cli.path().join("extra.txt"), format!("extra-{version}")).unwrap();
    };
    for input in ["first\r", "/new\rsecond\r"] {
        write("original");
        let mut tty = Pty::open(&mut cli.cmd([
            "--no-session",
            "--system-prompt",
            "base.txt",
            "--append-system-prompt",
            "extra.txt",
        ]));
        tty.ready().await;
        write("updated");
        tty.send("/reload\r").await;
        tty.until("Reloaded configuration and resources").await;
        if input.starts_with("/new") {
            write("rejected");
            fs::write(cli.home().join("mcp.json"), "{").unwrap();
            tty.send("/reload\r").await;
            tty.until("mcp.json").await;
        }
        tty.send(input).await;
        let (mut conn, req) = request(&sock).await;
        let messages = req["messages"].to_string();
        assert!(messages.contains("base-updated"), "{input}: {messages}");
        assert!(messages.contains("extra-updated"), "{input}: {messages}");
        say(&mut conn, "received").await;
        tty.until("received").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn toggling_thinking_preserves_other_sessions_settings() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
        cfg.ui.show_tokens = true;
        cfg.ui.inline_diffs = false;
        cfg.compaction.enabled = false;
        Ok(())
    })
    .unwrap();
    tty.send("\x14/quit\r").await;
    tty.done().await;
    let cfg = home.load().unwrap();
    assert!(cfg.ui.show_thinking);
    assert!(cfg.ui.show_tokens);
    assert!(!cfg.ui.inline_diffs);
    assert!(!cfg.compaction.enabled);
}

#[tokio::test]
async fn failed_settings_save_does_not_invert_the_next_toggle() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    let path = home.path().join("config.json");
    let saved = fs::read(&path).unwrap();
    fs::write(&path, "{").unwrap();
    tty.send("\x14").await;
    tty.until("Could not save settings").await;
    fs::write(path, saved).unwrap();
    tty.send("\x14/quit\r").await;
    tty.done().await;
    assert!(home.load().unwrap().ui.show_thinking);
}

#[tokio::test]
async fn thinking_toggle_repaints_completed_replies_in_both_layouts() {
    let sock = listen().await;
    for fullscreen in [false, true] {
        let cli = Cli::new();
        save(&cli, vec![route("local", sock.local_addr().unwrap())]);
        let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
        let (rows, cols) = tty.parser.screen().size();
        tty.parser = vt100::Parser::new(rows, cols, 1000);
        tty.ready().await;
        if fullscreen {
            tty.send("/settings\rfullscreen\r").await;
            tty.until_frame("fullscreen enabled", |screen| {
                screen
                    .lines()
                    .any(|line| line.contains("Fullscreen default") && line.contains("[on]"))
            })
            .await;
            tty.send("\x03").await;
        }
        tty.send("hello\r").await;
        let (mut conn, _) = request(&sock).await;
        respond(
            &mut conn,
            &[
                json!({"choices":[{"index":0,"delta":{"reasoning_content":format!("{}sample thought", "earlier thought\n".repeat(50))}}]}),
                json!({"choices":[{"index":0,"delta":{"content":"sample reply"}}]}),
                json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
            ],
        )
        .await;
        tty.until_idle("sample reply").await;
        let collapsed = tty.parser.screen().contents();
        assert!(!collapsed.contains("sample thought"));
        assert_eq!(collapsed.matches("Thinking…").count(), 1, "{collapsed}");
        tty.send("\x14").await;
        tty.until_frame("visible reasoning and reply", |frame| {
            frame.contains("sample thought") && frame.contains("sample reply")
        })
        .await;
        assert_eq!(tty.parser.screen().alternate_screen(), fullscreen);
        let frame = tty.parser.screen().contents();
        let lines: Vec<_> = frame.lines().map(str::trim).collect();
        assert!(
            lines
                .windows(3)
                .any(|w| w == ["sample thought", "", "sample reply"]),
            "{frame}"
        );
        for _ in 0..2 {
            tty.send("\x14").await;
            tty.until_frame("hidden long reasoning", |frame| {
                frame.matches("sample reply").count() == 1
                    && !frame.contains("thought")
                    && frame.matches("Thinking…").count() == 1
            })
            .await;
            tty.send("\x14").await;
            tty.until_frame("restored reasoning and reply", |frame| {
                frame.contains("sample thought") && frame.matches("sample reply").count() == 1
            })
            .await;
        }
        // Output disclosure must not own reasoning visibility.
        tty.send("\x0f").await;
        tty.send("\x14").await;
        tty.until_frame("hidden while expanded", |frame| {
            frame.contains("sample reply")
                && frame.contains("Thinking…")
                && !frame.contains("thought")
        })
        .await;
        assert_eq!(tty.parser.screen().alternate_screen(), fullscreen);
        tty.send("\x0fkept draft").await;
        tty.until_frame("hidden", |frame| {
            frame.contains("kept draft")
                && frame.matches("sample reply").count() == 1
                && !frame.contains("sample thought")
        })
        .await;
        if !fullscreen {
            for offset in (0..1000).step_by(usize::from(rows)) {
                tty.parser.screen_mut().set_scrollback(offset);
                let screen = tty.parser.screen();
                assert!(
                    !screen.contents().contains("thought"),
                    "stale reasoning at {offset}: {}",
                    screen.contents()
                );
                if screen.scrollback() < offset {
                    break;
                }
            }
            tty.parser.screen_mut().set_scrollback(0);
        }
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn older_thoughts_fold_before_they_reach_native_scrollback() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
    let (rows, cols) = tty.parser.screen().size();
    tty.parser = vt100::Parser::new(rows, cols, 1000);
    tty.ready().await;
    tty.send("\x14").await;
    tty.until_visible("Thinking shown").await;
    for n in 1..=6 {
        tty.send(&format!("turn-{n}\r")).await;
        let (mut conn, _) = request(&sock).await;
        respond(&mut conn, &[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":format!("{}hidden-detail-{n}", "hidden-detail reasoning\n".repeat(12))}}]}),
            json!({"choices":[{"index":0,"delta":{"content":format!("reply-{n}")}}]}),
            json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
        ]).await;
        tty.until_idle(&format!("reply-{n}")).await;
        let frame = tty.parser.screen().contents();
        assert!(frame.contains(&format!("hidden-detail-{n}")), "{frame}");
    }
    tty.send("\x14").await;
    tty.until_frame("last thought collapsed", |s| {
        s.contains("Thinking hidden") && s.contains("reply-6") && !s.contains("hidden-detail")
    })
    .await;
    assert!(!tty.parser.screen().alternate_screen());
    let mut seen = [false; 6];
    for offset in (0..1000).step_by(usize::from(rows)) {
        tty.parser.screen_mut().set_scrollback(offset);
        let screen = tty.parser.screen();
        let page = screen.contents();
        assert!(
            !page.contains("hidden-detail"),
            "scrollback at {offset}: {page}"
        );
        for (i, found) in seen.iter_mut().enumerate() {
            *found |= page.contains(&format!("reply-{}", i + 1));
        }
        if screen.scrollback() < offset {
            break;
        }
    }
    assert_eq!(seen, [true; 6]);
    tty.parser.screen_mut().set_scrollback(0);
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn inline_thinking_repaints_multiple_turns_after_visiting_settings() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    home.update_config::<_, ion_harness::config::ConfigError>(|cfg| {
        cfg.ui.show_thinking = true;
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
    tty.ready().await;
    for n in 1..=2 {
        tty.send(&format!("prompt-{n}\r")).await;
        let (mut conn, _) = request(&sock).await;
        respond(&mut conn, &[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":format!("private-{n}")}}]}),
            json!({"choices":[{"index":0,"delta":{"content":format!("answer-{n}")}}]}),
            json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
        ]).await;
        tty.until_idle(&format!("answer-{n}")).await;
    }
    assert!(!tty.parser.screen().alternate_screen());
    let frame = tty.parser.screen().contents();
    assert!(
        frame.contains("private-1") && frame.contains("private-2"),
        "{frame}"
    );
    tty.send("\x14").await;
    tty.until_frame("two collapsed thoughts", |s| {
        s.matches("Thinking…").count() == 2
            && !s.contains("private-")
            && s.matches("answer-").count() == 2
    })
    .await;
    // Visiting a picker invalidates inline row marks, but both visible
    // collapsed replies must still expand when we return.
    tty.send("/settings\r").await;
    tty.until_visible("Settings").await;
    tty.send("\x1b").await;
    tty.until_frame("inline replies restored", |s| {
        s.matches("Thinking…").count() == 2
    })
    .await;
    tty.send("\x14").await;
    tty.until_frame("both thoughts expanded", |s| {
        s.contains("private-1") && s.contains("private-2")
    })
    .await;
    tty.send("last\r").await;
    let (mut conn, _) = request(&sock).await;
    say(&mut conn, "last-answer").await;
    tty.until_idle("last-answer").await;
    tty.send("/quit\r").await;
    let exit = tty.take_until("\x1b[?2004l").await;
    let exit = String::from_utf8_lossy(&exit);
    assert!(
        !exit.contains("private-") && !exit.contains("\x1b[?1049"),
        "{exit:?}"
    );
    assert!(exit.contains("last-answer"), "{exit:?}");
    assert_eq!(exit.matches("Thinking…").count(), 2, "{exit:?}");
    tty.done().await;
    assert!(home.load().unwrap().ui.show_thinking);
}

#[tokio::test]
async fn tty_continuity_and_settings_use_the_saved_config() {
    use ion_agent::ScriptedProvider;
    use ion_ai::{Response, StopReason};

    let cli = Cli::new();
    cli.use_local("http://127.0.0.1:1/v1").await;
    let mut tty = Pty::open(&mut cli.cmd(["-c"]));
    tty.reply_cursor().await;
    tty.until("No previous session in this folder; started a new session")
        .await;
    tty.send("/settings\r").await;
    tty.until("Settings (1/").await;
    tty.send("\x1b[B\x1b[B\x1b[B\x1b[B\x1b[B \x1b[B\x1b[Dcache")
        .await;
    tty.until_visible("Show the last request’s cache hit rate")
        .await;
    tty.send("\r\x14\x03/quit\r").await;
    tty.done().await;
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
            }])
            .at(ion_harness::routes::bind(
                &IonHome::new(cli.home()),
                &IonHome::new(cli.home()).load().unwrap().active().unwrap(),
            )
            .unwrap()
            .0
            .as_ref()),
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
    let mut tty = Pty::open(&mut cli.cmd(["--continue"]));
    tty.reply_cursor().await;
    tty.until("saved here").await;
    tty.send("/quit\r").await;
    tty.done().await;

    for flag in ["-r", "--resume"] {
        let mut tty = Pty::open(&mut cli.cmd([flag]));
        tty.reply_cursor().await;
        tty.until("saved here").await;
        tty.send("\t").await;
        tty.until("saved elsewhere").await;
        tty.send("\x03/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn resume_on_the_same_model_uses_cold_start_effort_not_the_previous_session() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut base = route("base", sock.local_addr().unwrap());
    base.default_effort = Some(Effort::Medium);
    save(&cli, vec![base]);
    let serve = async {
        let (mut conn, req) = request(&sock).await;
        say(&mut conn, "ready to resume").await;
        req
    };
    let (out, req) = tokio::join!(cli.run(&["-p", "original prompt"]), serve);
    success(out);
    assert_eq!(req["reasoning_effort"], "medium");

    for (args, expected) in [(vec![], "medium"), (vec!["--thinking", "high"], "high")] {
        let mut tty = Pty::open(&mut cli.cmd(args));
        tty.ready().await;
        tty.send("/thinking low\r").await;
        tty.until_visible("Thinking level: low").await;
        tty.send("/thinking\r").await;
        tty.until_visible("Enter select").await;
        tty.send("\x1b[B").await;
        tty.until_visible("› medium").await;
        tty.send("\x1b").await;
        tty.until_frame("thinking picker closed", |s| {
            !s.contains("Enter select") && s.contains("low")
        })
        .await;
        tty.send("/resume\r").await;
        tty.until_visible("original prompt").await;
        tty.send("\r").await;
        tty.until_idle("ready to resume").await;
        tty.send("next turn\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(req["reasoning_effort"], expected);
        say(&mut conn, "finished").await;
        tty.until_idle("finished").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn resume_picker_checks_cli_thinking_against_the_saved_model() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    fs::create_dir_all(home.sessions()).unwrap();
    let rt = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: vec![],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }]),
        ModelRef {
            provider: ProviderId("openai".into()),
            model: ModelId("gpt-6.3-astra".into()),
        },
    )
    .cwd(cli.path())
    .build()
    .unwrap();
    let saved = rt
        .open_or_create(home.sessions().join("astra.db"))
        .await
        .unwrap();
    saved.prompt("saved on astra").await.unwrap();
    saved.close().await.unwrap();

    let mut tty = Pty::open(&mut cli.cmd(["--thinking", "minimal"]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("saved on astra").await;
    tty.send("\r").await;
    tty.until_visible("minimal is unsupported").await;
    tty.send("/session\r").await;
    tty.until("local/first").await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn initial_cli_and_stdin_prompts_are_literal() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    for piped in [false, true] {
        let mut cmd = cli.cmd(["--no-session", "--read-only"]);
        let stdin = if piped {
            let path = cli.path().join("prompt");
            fs::write(&path, "/etc/hosts\n").unwrap();
            Some(File::open(path).unwrap().into())
        } else {
            cmd.arg("/etc/hosts");
            None
        };
        let mut tty = Pty::with_stdin(&mut cmd, stdin);
        tty.reply_cursor().await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            "/etc/hosts"
        );
        say(&mut conn, "literal input accepted").await;
        tty.until("literal input accepted").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

async fn paused(home: &IonHome, route: &Route, cwd: &Path) -> PathBuf {
    let rt = Runtime::builder(
        HttpProvider::new(home.resolve_endpoint(route).unwrap()).unwrap(),
        ModelRef {
            provider: ProviderId(route.provider.clone()),
            model: ModelId(route.model.clone()),
        },
    )
    .cwd(cwd)
    .tools(
        ion_harness::select_tools(
            Default::default(),
            ion_harness::ToolSelection {
                access: ion_harness::Access::ReadOnly,
                ..Default::default()
            },
            vec![],
        )
        .unwrap(),
    )
    .build()
    .unwrap();
    let path = home.sessions().join("paused.db");
    rt.open_or_create(&path)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    let mut journal = SqliteJournal::open_existing(&path).unwrap();
    let start = TurnMachine::step(
        &journal.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("unfinished fixture".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    journal.commit(start.into_plan().unwrap()).unwrap();
    path
}

#[tokio::test]
async fn reopen_recovers_with_the_saved_route_and_workspace() {
    let sock = listen().await;
    let addr = sock.local_addr().unwrap();
    for flag in ["-c", "-r", "/resume"] {
        let cli = Cli::new();
        let cwd = cli.path().join("saved-workspace");
        fs::create_dir(&cwd).unwrap();
        fs::write(
            cwd.join("AGENTS.md"),
            "Instructions unique to the saved workspace.",
        )
        .unwrap();
        let mut today = route("today", addr);
        today.default_effort = Some(Effort::High);
        let old = route("recorded", addr);
        let home = save(&cli, vec![today, old.clone()]);
        let alias = cli.path().join("alias");
        std::os::unix::fs::symlink(&cwd, &alias).unwrap();
        // Launch through an alias just as a user can with --cwd. The
        // runtime records its resolved target, not the alias spelling.
        let path = paused(&home, &old, &alias).await;
        assert_eq!(
            SqliteHistory::open(&path)
                .unwrap()
                .header()
                .unwrap()
                .workspace
                .as_deref(),
            cwd.canonicalize().unwrap().to_str()
        );
        let mut cmd = cli.cmd(["--read-only"]);
        if flag != "/resume" {
            cmd.arg(flag);
        }
        if flag == "-c" {
            cmd.current_dir(&cwd);
        }
        let mut tty = Pty::open(&mut cmd);
        tty.reply_cursor().await;
        if flag == "/resume" {
            tty.send("start here\r").await;
            let (mut conn, req) = request(&sock).await;
            assert_eq!(req["model"], "today");
            say(&mut conn, "ready to leave").await;
            tty.until_idle("ready to leave").await;
            tty.send("/resume\r").await;
        }
        if flag != "-c" {
            tty.until_visible("Tab scope").await;
            tty.until("\x1b[?2026l").await;
            tty.send("\t").await;
            tty.until_visible("unfinished fixture").await;
            tty.send("unfinished\x10").await;
            tty.until(path.file_name().unwrap().to_str().unwrap()).await;
            tty.until("\x1b[?2026l").await;
            tty.send("\r").await;
        }
        tty.until("/recover").await;
        tty.send("/recover\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(req["model"], "recorded");
        assert!(req.get("reasoning_effort").is_none());
        assert!(req["messages"].as_array().unwrap().iter().any(|msg| {
            msg["content"]
                .as_str()
                .is_some_and(|s| s.contains("Instructions unique to the saved workspace."))
        }));
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            "unfinished fixture"
        );
        say(&mut conn, "recovered with saved authority").await;
        tty.until("recovered with saved authority").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert!(
            SqliteHistory::open(path)
                .unwrap()
                .unfinished_turn()
                .unwrap()
                .is_none()
        );
        assert_eq!(active(&home).model, "today");
    }
}

#[tokio::test]
async fn unavailable_paused_route_reopens_passively_and_recovers_after_login() {
    use ion_harness::auth::AuthStore;

    let sock = listen().await;
    for flag in ["-c", "-r"] {
        let cli = Cli::new();
        let cwd = cli.path().join("workspace");
        fs::create_dir(&cwd).unwrap();
        let mut old = route("recorded", sock.local_addr().unwrap());
        old.provider = "recorded-local".into();
        old.api_key_env = Some("ION_PTY_RECORDED_KEY".into());
        let home = save(
            &cli,
            vec![route("today", sock.local_addr().unwrap()), old.clone()],
        );
        let store = AuthStore::new(home.clone());
        store
            .save_api_key(&old.provider, "old-key".into())
            .await
            .unwrap();
        let path = paused(&home, &old, &cwd).await;
        let before = SqliteHistory::open(&path).unwrap().head().unwrap().rev;
        store.remove_api_key(&old.provider).await.unwrap();
        let mut tty = Pty::open(cli.cmd(["--read-only", flag]).current_dir(&cwd));
        tty.reply_cursor().await;
        if flag == "-r" {
            tty.until_frame("paused session ready to select", |screen| {
                screen.contains("unfinished fixture") && screen.contains("Enter resume")
            })
            .await;
            tty.send("\r").await;
        }
        tty.until("Paused turn requires recorded-local/recorded; run /login to recover or /new")
            .await;
        tty.send("/recover\r").await;
        tty.until_visible("Paused model unavailable").await;
        assert_eq!(
            SqliteHistory::open(&path).unwrap().head().unwrap().rev,
            before
        );
        super::auth::login_key(&mut tty, &old.provider).await;
        tty.until("Active model recorded-local/recorded reloaded")
            .await;
        tty.send("/recover\r").await;
        let (mut conn, headers, req) = crate::auth::request(&sock, "/v1/chat/completions").await;
        assert_eq!(
            headers["authorization"],
            format!("Bearer {}", super::auth::KEY)
        );
        assert_eq!(decode(&req)["model"], "recorded");
        say(&mut conn, "recovered exact route").await;
        tty.until("recovered exact route").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(active(&home).model, "today");
    }
}

#[tokio::test]
async fn new_refuses_live_work_and_restores_follow_ups_without_sending() {
    for saved in [false, true] {
        let sock = listen().await;
        let cli = Cli::new();
        let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
        let mut cmd = cli.cmd(["--read-only", "--fullscreen"]);
        if !saved {
            cmd.arg("--no-session");
        }
        let mut tty = Pty::open(&mut cmd);
        tty.ready().await;
        tty.send("keep running\r").await;
        let (mut conn, _) = request(&sock).await;
        tty.send("first\x1b[13;3usecond\x1b[13;3u/new\r").await;
        tty.until_frame("blocked switch", |s| {
            s.contains("Wait for work to finish") && s.contains("first") && s.contains("second")
        })
        .await;
        say(&mut conn, "ran to completion").await;
        tty.until_idle("ran to completion").await;
        tty.send(" edited\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            conversation(&req),
            [
                ("user", "keep running"),
                ("assistant", "ran to completion"),
                ("user", "first\n\nsecond edited"),
            ]
        );
        say(&mut conn, "safe to switch").await;
        tty.until_idle("safe to switch").await;
        tty.send("/new\r").await;
        if !saved {
            tty.until_visible("Discard memory-only conversation?").await;
            tty.send("\r").await;
            tty.until_frame("kept conversation", |s| {
                s.contains("safe to switch") && !s.contains("Discard memory-only")
            })
            .await;
            tty.send("/new\r").await;
            tty.until_visible("Discard memory-only conversation?").await;
            tty.send("\x1b[B\r").await;
        }
        tty.send("fresh start\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(conversation(&req), [("user", "fresh start")]);
        say(&mut conn, "switch complete").await;
        tty.until_idle("switch complete").await;
        tty.send("/quit\r").await;
        tty.done().await;
        if saved {
            let mut inputs: Vec<_> = fs::read_dir(home.sessions())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "db"))
                .map(|path| journal_inputs(&path))
                .collect();
            inputs.sort();
            assert_eq!(
                inputs,
                [
                    vec!["fresh start"],
                    vec!["keep running", "first\n\nsecond edited"]
                ]
            );
        }
    }
}

pub(super) async fn settle_before_compact(tty: &mut Pty, chat: &TcpListener, prompt: &str) {
    tty.send(prompt).await;
    let (mut conn, _) = request(chat).await;
    // The previous answer can still be visible. Wait for this turn to start,
    // then for the UI to observe the join, not just the journal's TurnEnded.
    tty.until_visible(" Working").await;
    say(&mut conn, "settled answer").await;
    tty.until_idle("settled answer").await;
}

#[tokio::test]
async fn compact_reports_no_op_success_local_fallback_and_busy_error() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--read-only"]));
    tty.ready().await;
    tty.send("/compact\r").await;
    tty.until("No settled context to compact").await;
    for (task, text, status) in [
        (
            "preserve public names\r",
            "compact summary",
            "Context compacted",
        ),
        (
            "update tests\r",
            "",
            "Context compacted with local fallback",
        ),
    ] {
        settle_before_compact(&mut tty, &sock, task).await;
        tty.send("/compact\r").await;
        let (mut conn, req) = request(&sock).await;
        assert!(
            req["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Summarize the settled transcript")
        );
        say(&mut conn, text).await;
        tty.until_visible(status).await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
    let mut tty = Pty::open(&mut cli.cmd(["--read-only", "--continue"]));
    tty.reply_cursor().await;
    tty.until_visible("Compaction · local fallback").await;
    tty.send("hold this turn\r").await;
    let (_conn, req) = request(&sock).await;
    let messages = req["messages"].to_string();
    for task in ["preserve public names", "update tests"] {
        assert_eq!(messages.matches(task).count(), 1, "{messages}");
    }
    tty.send("/compact\r").await;
    tty.until("A turn is active. Press Esc to stop it first.")
        .await;
    tty.send("/quit\r").await;
    tty.done().await;
}

async fn seeded(
    cwd: &Path,
    dir: &Path,
    name: &str,
    prompt: &str,
    reply: &str,
    clock: impl Clock + 'static,
) -> PathBuf {
    let home = IonHome::new(dir.parent().unwrap().to_path_buf());
    let saved = home
        .load()
        .unwrap()
        .route("local", "test")
        .unwrap_or_else(|| route("test", "127.0.0.1:1"));
    let rt = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: vec![ContentPart::Text(reply.into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }])
        .at(ion_harness::routes::bind(&home, &saved).unwrap().0.as_ref()),
        ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("test".into()),
        },
    )
    .cwd(cwd)
    .clock(clock)
    .build()
    .unwrap();
    let path = dir.join(format!("{name}.db"));
    let session = rt.open_or_create(&path).await.unwrap();
    session.prompt(prompt).await.unwrap();
    session.close().await.unwrap();
    path
}

#[tokio::test]
async fn no_session_rejects_resume_and_keeps_new_in_memory() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let path = seeded(
        cli.path(),
        &dir,
        "saved",
        "stored prompt",
        "reply",
        SystemClock::default(),
    )
    .await;
    let history = SqliteHistory::open(path).unwrap();
    let before = history.reopen_state().unwrap().identity();
    let mut tty = Pty::sized(&mut cli.cmd(["--fullscreen", "--no-session"]), None, 48, 24);
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_frame("direct resume refusal", |frame| {
        assert!(!frame.contains("Sessions ·"), "{frame}");
        assert!(!frame.contains("stored prompt"), "{frame}");
        frame
            .lines()
            .any(|line| line.trim() == "/resume cannot be used with --no-session")
    })
    .await;
    tty.send("/new\r").await;
    tty.until_frame("fresh memory session", |s| {
        s.contains("ephemeral") && !s.contains("--no-session")
    })
    .await;
    tty.send("/session\r").await;
    tty.until_visible("Journal: in memory").await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
    assert_eq!(history.reopen_state().unwrap().identity(), before);
}

#[tokio::test]
async fn resume_and_new_show_model_resolution_notices() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("available", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    seeded(
        cli.path(),
        &dir,
        "saved",
        "stored prompt",
        "reply",
        SystemClock::default(),
    )
    .await;
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen"]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("stored prompt").await;
    tty.send("\r").await;
    tty.until_visible("Saved model local/test unavailable")
        .await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.default_model = None;
        cfg.last_model = None;
        Ok(())
    })
    .unwrap();
    tty.send("/new\r").await;
    tty.until_visible("Using local/available (use /model to switch)")
        .await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn continue_refuses_a_busy_writer_until_explicit_relaunch() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let path = seeded(
        cli.path(),
        &dir,
        "busy",
        "first prompt",
        "original reply",
        SystemClock::default(),
    )
    .await;
    let writer = SqliteJournal::open_existing(&path).unwrap();
    let out = cli.run(&["--continue", "-p", "do not run"]).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Session already open"));

    let mut cmd = cli.cmd(["--continue"]);
    cmd.stderr(Stdio::piped());
    let mut tty = Pty::open(&mut cmd);
    let mut stderr = tokio::io::BufReader::new(tty.child.stderr.take().unwrap());
    let mut line = String::new();
    timeout(
        WAIT,
        tokio::io::AsyncBufReadExt::read_line(&mut stderr, &mut line),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(line.contains("Session already open"), "{line}");
    assert!(
        !timeout(WAIT, tty.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    drop(tty);
    let journals: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "db"))
        .collect();
    assert_eq!(journals, [path]);

    drop(writer);
    let mut tty = Pty::open(&mut cli.cmd(["--continue"]));
    tty.ready().await;
    tty.until_visible("original reply").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn redirected_workspace_cannot_rehome_a_saved_conversation() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let [work, alias, other] = ["work", "alias", "other"].map(|name| cli.path().join(name));
    fs::create_dir(&work).unwrap();
    fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(&work, &alias).unwrap();
    let path = seeded(
        &alias,
        &dir,
        "saved",
        "saved prompt",
        "saved reply",
        SystemClock::default(),
    )
    .await;
    let history = SqliteHistory::open(&path).unwrap();
    let before = history.rev().unwrap();
    fs::rename(&work, cli.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(&other, &work).unwrap();

    let db = path.to_str().unwrap();
    for (args, reason) in [
        (
            ["--session", db, "-p", "wrong project"].as_slice(),
            "Saved workspace",
        ),
        (
            &["--cwd", "other", "-c", "-p", "wrong project"],
            "No previous session",
        ),
    ] {
        let out = cli.run(args).await;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(reason), "{err}");
        assert_eq!(history.rev().unwrap(), before);
    }
    let mut tty = Pty::open(&mut cli.cmd(["--cwd", "other"]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("Tab scope").await;
    assert!(!tty.parser.screen().contents().contains("saved prompt"));
    tty.send("\t").await;
    tty.until_visible("saved prompt").await;
    tty.send("\r").await;
    tty.until_visible("Saved workspace").await;
    assert_eq!(history.rev().unwrap(), before);
    tty.send("/quit\r").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--session", db, "--cwd", "other"]));
    tty.reply_cursor().await;
    tty.until_visible("saved reply").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn folder_resume_rejects_a_session_advanced_from_another_workspace() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let path = seeded(
        cli.path(),
        &dir,
        "saved",
        "listed in A",
        "reply in A",
        SystemClock::default(),
    )
    .await;
    let before = SqliteHistory::open(&path).unwrap().header().unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["-r"]));
    tty.ready().await;
    tty.until("listed in A").await;
    tty.until("\x1b[?2026l").await;

    let other = cli.path().join("other");
    fs::create_dir(&other).unwrap();
    seeded(
        &other,
        &dir,
        "saved",
        "advanced in B",
        "reply in B",
        SystemClock::default(),
    )
    .await;
    let after = SqliteHistory::open(&path).unwrap().header().unwrap();
    assert_eq!(after.session, before.session);
    assert!(after.rev > before.rev);
    assert_eq!(
        after.workspace.as_deref().map(Path::new),
        Some(other.canonicalize().unwrap().as_path())
    );
    tty.send("\r").await;
    tty.until("list sessions again").await;
    assert!(SqliteJournal::open_existing(&path).is_ok());
    tty.send("\x03").await;
    tty.done().await;
}

#[tokio::test]
async fn resume_active_row_is_a_no_op_but_same_id_backup_switches() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let path = seeded(
        cli.path(),
        &dir,
        "original",
        "first prompt",
        "first reply",
        SystemClock::default(),
    )
    .await;
    let backup = dir.join("backup.db");
    fs::copy(&path, &backup).unwrap();
    seeded(
        cli.path(),
        &dir,
        "backup",
        "backup prompt",
        "backup-only reply",
        SystemClock::default(),
    )
    .await;
    assert_eq!(
        SqliteHistory::open(&path)
            .unwrap()
            .header()
            .unwrap()
            .session,
        SqliteHistory::open(&backup)
            .unwrap()
            .header()
            .unwrap()
            .session
    );

    let mut tty = Pty::open(&mut cli.cmd(["--session", path.to_str().unwrap()]));
    tty.ready().await;
    tty.until("first reply").await;
    tty.send("/name active branch\r").await;
    tty.until("Session name saved").await;
    tty.send("/resume\r").await;
    tty.until("Sessions · folder (1/2)").await;
    tty.until("Recent activity").await;
    tty.until("Rev ").await;
    tty.until("\x1b[?2026l").await;
    // The terminal diff skips unchanged letters in Recent/Newest.
    tty.send("\x13").await;
    tty.until("created").await;
    tty.send("\x13").await;
    tty.until("activity").await;
    tty.send("\x0e").await;
    tty.until_frame("named session", |s| {
        s.contains("Sessions · folder · named (1/1)") && s.contains("active branch")
    })
    .await;
    tty.send("\x0e").await;
    tty.until_frame("all sessions", |s| {
        s.contains("Sessions · folder (") && s.contains("/2)")
    })
    .await;
    tty.send("original.db").await;
    tty.until_frame("current journal", |s| {
        s.contains("Sessions · folder (1/1)") && s.contains("Enter return") && s.contains('✓')
    })
    .await;
    tty.send("\r").await;
    let frame = tty.take_until("\x1b[?2026l").await;
    assert!(!String::from_utf8_lossy(&frame).contains("writer lease"));
    tty.send("/resume\r").await;
    tty.until("Sessions · folder (1/2)").await;
    tty.send("backup.db").await;
    tty.until_frame("different journal", |s| {
        s.contains("Sessions · folder (1/1)") && s.contains("Enter resume") && !s.contains('✓')
    })
    .await;
    tty.send("\r").await;
    tty.until("backup-only reply").await;
    tty.send("/quit\r").await;
    tty.until(&format!(
        "ion --session '{}'",
        backup.canonicalize().unwrap().display()
    ))
    .await;
    tty.done().await;
}

#[tokio::test]
async fn resume_finds_later_user_and_assistant_text_in_the_selected_scope() {
    let cli = Cli::new();
    let dir = save(&cli, vec![route("test", "127.0.0.1:1")]).sessions();
    fs::create_dir_all(&dir).unwrap();
    let other = cli.path().join("other");
    fs::create_dir(&other).unwrap();
    let clock = SystemClock::default;
    seeded(
        cli.path(),
        &dir,
        "local",
        "Opening",
        "quartz green and blue",
        clock(),
    )
    .await;
    seeded(&other, &dir, "remote", "Opening", "First answer", clock()).await;
    let path = seeded(
        &other,
        &dir,
        "remote",
        "Locate QUARTZ",
        "Found green\n  blue",
        clock(),
    )
    .await;
    let mut writer = SqliteJournal::open_existing(&path).unwrap();
    writer.set_name(Some("Migration")).unwrap();

    let mut tty = Pty::open(&mut cli.cmd([] as [&str; 0]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("Sessions · folder (1/1)").await;
    let query = "quartz \"GREEN blue\"";
    tty.send(query).await;
    tty.until_frame("phrase must be contiguous", |s| {
        s.contains(query) && s.contains("No matches")
    })
    .await;
    tty.send("\t\x0e").await;
    tty.until_frame("named conversation in another folder", |s| {
        s.contains(query)
            && s.contains("Sessions · all · named (1/1)")
            && s.contains("Migration")
            && s.contains("Opening")
    })
    .await;
    // Searching did not require the writer lease. Release it for the switch.
    drop(writer);
    tty.send("\r").await;
    tty.until_visible("Locate QUARTZ").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn resume_search_reaches_a_session_older_than_the_fifty_newest() {
    use ion_session::{FakeClock, InstantMs};

    let cli = Cli::new();
    save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = cli.home().join("sessions");
    fs::create_dir_all(&dir).unwrap();
    // A fixed epoch wall clock keeps this session behind every newer fixture.
    let old = seeded(
        cli.path(),
        &dir,
        "older",
        "older-fifty marker alpha",
        "old session settled reply",
        FakeClock::new(InstantMs(0), WallMs(1)),
    )
    .await;
    for i in 0..50 {
        seeded(
            cli.path(),
            &dir,
            &format!("newer-{i:02}"),
            &format!("newer fixture {i}"),
            "newer settled reply",
            SystemClock::default(),
        )
        .await;
    }
    let hdr = SqliteHistory::open(&old).unwrap().header().unwrap();
    let id = &hdr.session.0;
    let short = &id[id.char_indices().rev().nth(7).map_or(0, |(i, _)| i)..];

    let mut tty = Pty::open(&mut cli.cmd(["-r"]));
    tty.ready().await;
    let query = "ALPHA older.db \"older-fifty marker\" settled";
    tty.send(query).await;
    // A partial query can already match. Confirm only after the full filter and
    // the older session's identity have appeared in the same completed frame.
    tty.until_frame("older session selected", |frame| {
        frame.contains(query)
            && frame.contains("1/1)")
            && frame.contains(short)
            && frame.contains("older-fifty marker alpha")
            && frame.contains("Enter resume")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("older session resumed", |frame| {
        frame.contains("old session settled reply") && frame.contains("older-fifty marker alpha")
    })
    .await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn fork_checks_the_prefix_workspace_before_publication() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let old = cli.path().join("old");
    fs::create_dir(&old).unwrap();
    let src = seeded(
        &old,
        cli.path(),
        "source",
        "first",
        "reply",
        SystemClock::default(),
    )
    .await;
    fs::remove_dir(old).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--cwd", ".", "--session", "source.db"]));
    tty.reply_cursor().await;
    tty.until("reply").await;
    tty.send("\x1b\x1b").await;
    tty.until("Fork session").await;
    tty.until("\x1b[?2026l").await;
    tty.send("\r\x1b[27u").await;
    tty.until_visible("Saved workspace").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(fs::read_dir(home.sessions()).unwrap().count(), 0);
    assert!(SqliteHistory::open(src).unwrap().rev().unwrap().0 > 0);
}

pub(super) fn conversation(req: &Value) -> Vec<(&str, &str)> {
    req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .collect()
}

async fn recall_command(tty: &mut Pty, command: &str) {
    tty.send(&format!("\x12{command}")).await;
    tty.until_frame("command in history", |s| {
        s.contains("Prompt history (1/1)") && s.contains(&format!("› {command}"))
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("recalled command", |s| {
        s.contains(command) && !s.contains("Enter recall")
    })
    .await;
    tty.confirm_draft().await;
}

async fn select_session(tty: &mut Pty, name: &str) {
    tty.until_visible("Sessions · folder (1/").await;
    tty.send(name).await;
    tty.until_visible("Sessions · folder (1/1)").await;
    tty.send("\r").await;
}

fn journal_inputs(path: &Path) -> Vec<String> {
    SqliteHistory::open(path)
        .unwrap()
        .page(ion_session::Seq(0), 64)
        .unwrap()
        .into_iter()
        .filter_map(|r| match r.entry {
            ion_session::Entry::TurnStarted { input, .. } => {
                let [ContentPart::Text(text)] = input.parts.as_slice() else {
                    panic!("unexpected input: {input:?}")
                };
                Some(text.to_string())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn prompt_templates_edit_reload_and_submit_literal_user_text() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let project = cli.path().join(".ion/prompts");
    let home = cli.home().join("prompts");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(project.join("pick-me.md"), "shadowed project text").unwrap();
    fs::write(project.join("quit.md"), "not a real command").unwrap();
    fs::write(project.join("second.md"), "another choice").unwrap();
    let file = home.join("pick-me.md");
    fs::write(&file, "---\ndescription: Inspect staged files\nargument-hint: '[focus]'\n---\n!touch unexpected; ${1:-safe} | ${@:2:2} | $4").unwrap();
    let journal = cli.path().join("saved.db");
    let mut tty = Pty::open(cli.cmd(["--session"]).arg(&journal));
    tty.ready().await;
    tty.send("/prompts\r").await;
    tty.until_frame("deduplicated template list", |s| {
        s.contains("Prompt templates (1/2)")
            && s.contains("/pick-me [focus]")
            && s.contains("/second")
            && !s.contains("/quit")
    })
    .await;
    tty.send("staged").await;
    tty.until_visible("Prompt templates (1/1)").await;
    tty.send("\r").await;
    tty.until_frame("editable template invocation", |s| {
        s.contains("/pick-me") && !s.contains("Prompt templates") && !s.contains("[focus]")
    })
    .await;
    fs::write(&file, "/quit").unwrap();
    tty.send("'' 'two words' three $1\r").await;
    let (mut conn, req) = request(&sock).await;
    let expanded = "!touch unexpected; safe | two words three | $1";
    let msgs = req["messages"].as_array().unwrap();
    assert_eq!(msgs.last().unwrap()["role"], "user");
    assert_eq!(msgs.last().unwrap()["content"], expanded);
    assert!(!req.to_string().contains("Inspect staged files"));
    assert!(!msgs[0].to_string().contains("unexpected; safe"));
    assert!(!cli.path().join("unexpected").exists());
    say(&mut conn, "first accepted").await;
    tty.until_idle("first accepted").await;
    tty.send("\x12").await;
    tty.until_frame("raw invocation in history", |s| {
        s.contains("Prompt history") && s.contains("/pick-me '' 'two words' three $1")
    })
    .await;
    tty.send("\x03/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    tty.send("/pick-m").await;
    tty.until_frame("updated completion", |s| {
        s.contains("/pick-me") && s.contains("/quit")
    })
    .await;
    tty.send("\t\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "/quit"
    );
    say(&mut conn, "second accepted").await;
    tty.until_idle("second accepted").await;
    tty.send("//pick-me now\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "/pick-me now"
    );
    say(&mut conn, "literal accepted").await;
    tty.until_idle("literal accepted").await;
    fs::write(&file, "").unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    tty.send("/pick-me still-editing\r").await;
    tty.until_frame("invalid personal template keeps the draft", |frame| {
        frame.contains("Unknown command") && frame.contains("/pick-me still-editing")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
    assert_eq!(
        journal_inputs(&journal),
        [expanded, "/quit", "/pick-me now"]
    );
}

#[tokio::test]
async fn queued_template_and_identical_literal_keep_distinct_recall_across_reload() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let dir = cli.path().join(".ion/prompts");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("again.md");
    fs::write(&file, "before: $1").unwrap();
    // A CLI prompt that exactly matches a template is still literal.
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "/again task"]));
    tty.reply_cursor().await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(conversation(&req), [("user", "/again task")]);
    tty.send("/again task\x1b[13;3u").await;
    tty.until_visible("Follow-up: /again task").await;
    say(&mut conn, "first done").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(conversation(&req).last(), Some(&("user", "before: task")));
    say(&mut conn, "queued done").await;
    tty.until_idle("queued done").await;

    fs::write(&file, "after: $1").unwrap();
    tty.send("/reload\r").await;
    tty.until_visible("Reloaded configuration").await;
    tty.send("\x12again").await;
    tty.until_frame("command and literal recall", |frame| {
        frame.contains("Prompt history (1/2)")
            && frame.contains("› /again task")
            && frame.contains("Literal · /again task")
    })
    .await;
    tty.send("\x12").await;
    tty.until_visible("› Literal · /again task").await;
    tty.send("\r").await;
    tty.until_visible("Literal text").await;
    tty.confirm_draft().await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(conversation(&req).last(), Some(&("user", "/again task")));
    say(&mut conn, "literal done").await;
    tty.until_idle("literal done").await;
    tty.send("\x12again\x12").await;
    tty.until_visible("› /again task").await;
    tty.send("\r").await;
    tty.until_frame("editable command", |frame| {
        frame.contains("/again task") && !frame.contains("Prompt history")
    })
    .await;
    tty.confirm_draft().await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(conversation(&req).last(), Some(&("user", "after: task")));
    say(&mut conn, "recalled done").await;
    tty.until_idle("recalled done").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn switching_projects_rebinds_same_named_skills_and_templates_in_both_directions() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    for name in ["alpha", "beta"] {
        let cwd = cli.path().join(name);
        let skill = cwd.join(".agents/skills/check");
        fs::create_dir_all(&skill).unwrap();
        let templates = cwd.join(".ion/prompts");
        fs::create_dir_all(&templates).unwrap();
        fs::write(templates.join("check.md"), format!("template-{name}")).unwrap();
        fs::write(cwd.join("AGENTS.md"), format!("instructions-{name}")).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: check\ndescription: procedure-{name}\n---\nbody-{name}\n"),
        )
        .unwrap();
        seeded(
            &cwd,
            &dir,
            name,
            name,
            &format!("ready-{name}"),
            SystemClock::default(),
        )
        .await;
    }

    let mut tty = Pty::open(&mut cli.cmd(["--session", dir.join("alpha.db").to_str().unwrap()]));
    tty.ready().await;
    tty.until_visible("ready-alpha").await;
    for (from, to) in [("alpha", "beta"), ("beta", "alpha")] {
        tty.send("/resume\r").await;
        tty.until_visible("Tab scope").await;
        tty.send("\t").await;
        tty.until_visible("Sessions · all (1/2)").await;
        tty.send(&format!("{to}.db")).await;
        tty.until_visible("Sessions · all (1/1)").await;
        tty.send("\r").await;
        tty.until_visible(&format!("ready-{to}")).await;
        tty.send("/skill:check verify\r").await;
        let (mut conn, req) = request(&sock).await;
        let messages = req["messages"].to_string();
        for key in ["instructions", "procedure", "body"] {
            assert!(
                messages.contains(&format!("{key}-{to}")),
                "missing {key}-{to}"
            );
            assert!(
                !messages.contains(&format!("{key}-{from}")),
                "stale {key}-{from}"
            );
        }
        say(&mut conn, "checks done").await;
        tty.until_idle("checks done").await;
        tty.send("/check\r").await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            format!("template-{to}")
        );
        say(&mut conn, "template checked").await;
        tty.until_idle("template checked").await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn failed_resume_requires_fresh_confirmation_for_shell_typeahead() {
    for split in [false, true] {
        failed_resume_typeahead(split).await;
    }
}

async fn failed_resume_typeahead(split: bool) {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let locked = seeded(
        cli.path(),
        &dir,
        "locked",
        "held",
        "elsewhere",
        SystemClock::default(),
    )
    .await;
    let _writer = SqliteJournal::open_existing(locked).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen"]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("Sessions · folder (1/").await;
    tty.send("locked.db").await;
    tty.until_visible("Sessions · folder (1/1)").await;
    // Neither Enter nor Alt+Enter authorizes execution in the task the
    // user tried to leave, even if the paste ends after the failure frame.
    if split {
        tty.send("\r!printf \x1b[200~once").await;
        tty.until_visible("Session already open").await;
        tty.send(" >> effects\x1b[201~\r\x1b[13;3u\r").await;
    } else {
        // Leave confirmations beyond the first input batch, too.
        tty.send(&format!(
            "\r!printf once >> effects\r\x1b[13;3u{}",
            "\r".repeat(40)
        ))
        .await;
    }
    tty.until_frame("refused switch with editable command", |s| {
        s.contains("Session already open") && s.contains("!printf once >> effects")
    })
    .await;
    tty.send("; printf '%s%s' FRESH_ ENTER").await;
    tty.until_visible("effects; printf '%s%s' FRESH_ ENTER")
        .await;
    assert!(!cli.path().join("effects").exists());
    tty.send("\r").await;
    tty.until_visible("FRESH_ENTER").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(
        fs::read_to_string(cli.path().join("effects")).unwrap(),
        "once"
    );
}

#[tokio::test]
async fn switching_does_not_strand_a_draft_in_an_unreachable_journal() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    seeded(
        cli.path(),
        &dir,
        "listed",
        "other prompt",
        "other answer",
        SystemClock::default(),
    )
    .await;
    let missing = cli.path().join("missing");
    fs::create_dir(&missing).unwrap();
    let path = seeded(
        &missing,
        &dir,
        "visible",
        "saved prompt",
        "saved answer",
        SystemClock::default(),
    )
    .await;
    let id = SqliteHistory::open(path)
        .unwrap()
        .header()
        .unwrap()
        .session
        .0;
    fs::remove_dir(&missing).unwrap();
    // External and empty unnamed journals are hidden. The visible journal
    // opened with an override can't be reopened by the picker either.
    for args in [
        vec!["--session", "custom.db"],
        vec![],
        vec!["--session", &id, "--cwd", "."],
    ] {
        let mut tty = Pty::open(&mut cli.cmd(args));
        tty.ready().await;
        tty.send("/resume\r").await;
        tty.until_visible("Sessions · folder").await;
        tty.send("\x1b[27uunsent text").await;
        tty.until_visible("unsent text").await;
        recall_command(&mut tty, "/resume").await;
        select_session(&mut tty, "listed.db").await;
        tty.until_frame("draft still reachable", |s| {
            s.contains("Can't reopen via /resume") && s.contains("unsent text")
        })
        .await;
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn switching_from_an_unlisted_journal_requires_consent_to_lose_cut_text() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    seeded(
        cli.path(),
        &dir,
        "listed",
        "other prompt",
        "other answer",
        SystemClock::default(),
    )
    .await;
    let mut tty = Pty::open(&mut cli.cmd(["--session", "custom.db"]));
    tty.ready().await;
    tty.send("finish the migration\x15/resume\r").await;
    select_session(&mut tty, "listed.db").await;
    tty.until_visible("Discard cut text?").await;
    tty.send("\r\x19").await;
    tty.until_frame("cut text recovered", |s| {
        s.contains("finish the migration") && !s.contains("Discard cut text?")
    })
    .await;
    tty.send("\x15/resume\r").await;
    select_session(&mut tty, "listed.db").await;
    tty.until_visible("Discard cut text?").await;
    let writer = SqliteJournal::open_existing(dir.join("listed.db")).unwrap();
    tty.send("\x1b[B\r").await;
    tty.until_visible("Session already open").await;
    drop(writer);
    tty.send("\x19").await;
    tty.until_visible("finish the migration").await;
    tty.send("\x15/resume\r").await;
    select_session(&mut tty, "listed.db").await;
    tty.until_visible("Discard cut text?").await;
    tty.send("\x1b[B\r").await;
    tty.until_visible("other answer").await;
    tty.send("\x19marker").await;
    tty.until_visible("marker").await;
    assert!(
        !tty.parser
            .screen()
            .contents()
            .contains("finish the migration")
    );
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn resume_preserves_cut_text_only_in_its_original_session() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    for name in ["alpha", "beta"] {
        seeded(
            cli.path(),
            &dir,
            name,
            "question",
            &format!("{name} reply"),
            SystemClock::default(),
        )
        .await;
    }
    let a = dir.join("alpha.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", a.to_str().unwrap()]));
    tty.ready().await;
    tty.until_visible("alpha reply").await;
    tty.send("finish the migration\x15/resume\r").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("beta reply").await;
    tty.send("\x19marker").await;
    tty.until_visible("marker").await;
    assert!(
        !tty.parser
            .screen()
            .contents()
            .contains("finish the migration")
    );
    tty.send("\x15/resume\r").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_frame("alpha restored", |s| {
        s.contains("alpha reply") && !s.contains("Sessions · folder")
    })
    .await;
    tty.send("\x19").await;
    tty.until_visible("finish the migration").await;
    assert_eq!(journal_inputs(&a), ["question"]);
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn parked_cuts_require_the_original_history_not_just_the_same_file() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let seed = async |name: &'static str, prompt: &'static str| {
        seeded(
            cli.path(),
            &dir,
            name,
            prompt,
            prompt,
            SystemClock::default(),
        )
        .await
    };
    let path = seed("alpha", "shared start").await;
    let copy = dir.join("copy.db");
    fs::copy(&path, &copy).unwrap();
    seed("alpha", "original turn").await;
    seed("copy", "diverged turn").await;
    let original = dir.join("original.backup");
    fs::copy(&path, &original).unwrap();
    seed("beta", "other session").await;
    let mut tty = Pty::open(&mut cli.cmd(["--fullscreen", "--session", path.to_str().unwrap()]));
    tty.ready().await;
    tty.until_visible("original turn").await;
    tty.send("only for original\x15/resume\r").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("other session").await;

    // Restore a backup in place, preserving path, inode, ID and revision.
    fs::copy(&copy, &path).unwrap();
    tty.send("/resume\r").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_frame("replacement has a separate editor", |frame| {
        frame.contains("diverged turn") && frame.contains("History changed")
    })
    .await;
    tty.send("\x19marker").await;
    tty.until_visible("marker").await;
    assert!(!tty.parser.screen().contents().contains("only for original"));
    tty.send("\x15/resume\r").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("other session").await;

    // An append to the restored original must not strand its editor.
    fs::copy(&original, &path).unwrap();
    seed("alpha", "newer turn").await;
    tty.send("/resume\r").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_visible("newer turn").await;
    tty.send("\x19").await;
    tty.until_visible("only for original").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn resume_keeps_unsent_input_with_its_journal() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", sock.local_addr().unwrap())]);
    let dir = home.sessions();
    fs::create_dir_all(&dir).unwrap();
    let a = seeded(
        cli.path(),
        &dir,
        "alpha",
        "alpha question",
        "alpha reply",
        SystemClock::default(),
    )
    .await;
    let b = dir.join("beta.db");
    fs::copy(&a, &b).unwrap();
    seeded(
        cli.path(),
        &dir,
        "beta",
        "beta question",
        "beta reply",
        SystemClock::default(),
    )
    .await;
    let mut tty = Pty::open(&mut cli.cmd(["--session", a.to_str().unwrap()]));
    tty.ready().await;
    tty.until_visible("alpha reply").await;
    tty.send("/resume\r").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_frame("back to alpha", |s| !s.contains("Sessions · folder"))
        .await;

    let log = "private log 界\n".repeat(24);
    tty.send(&format!("inspect \x1b[200~{log}\x1b[201~end\x1b[D!"))
        .await;
    tty.until_visible("inspect [Paste · 24 lines]en!d").await;
    let writer = SqliteJournal::open_existing(&b).unwrap();
    recall_command(&mut tty, "/resume").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("Session already open").await;
    assert!(
        tty.parser
            .screen()
            .contents()
            .contains("inspect [Paste · 24 lines]en!d")
    );
    drop(writer);

    recall_command(&mut tty, "/resume").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("beta reply").await;
    tty.send("beta work\r").await;
    let (mut running, req) = request(&sock).await;
    assert_eq!(conversation(&req).last(), Some(&("user", "beta work")));
    tty.send("beta correction\x1b[13;3u/resume\r").await;
    tty.until_visible("Sessions · folder (1/").await;
    say(&mut running, "beta settled").await;
    tty.until_visible("beta settled").await;
    select_session(&mut tty, "alpha.db").await;
    tty.until_visible("inspect [Paste · 24 lines]en!d").await;
    tty.send("\x1b[45;5uX\r").await;
    let (mut conn, req) = request(&sock).await;
    let draft = format!("inspect {log}enXd");
    assert_eq!(
        conversation(&req),
        [
            ("user", "alpha question"),
            ("assistant", "alpha reply"),
            ("user", draft.as_str())
        ]
    );
    say(&mut conn, "alpha done").await;
    tty.until_idle("alpha done").await;
    tty.send("/resume\r").await;
    select_session(&mut tty, "beta.db").await;
    tty.until_visible("beta correction").await;
    tty.send(" edited\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        conversation(&req).last(),
        Some(&("user", "beta correction edited"))
    );
    say(&mut conn, "beta done").await;
    tty.until_idle("beta done").await;

    // A refused switch is not a dismissal: don't silently start the queue
    // in the session the user tried to leave.
    // The inactive journal no longer has a writer in this process.
    drop(SqliteJournal::open_existing(&a).unwrap());
    let locked = seeded(
        cli.path(),
        &dir,
        "locked",
        "held",
        "elsewhere",
        SystemClock::default(),
    )
    .await;
    let writer = SqliteJournal::open_existing(locked).unwrap();
    tty.send("last check\r").await;
    let (mut conn, _) = request(&sock).await;
    tty.send("hold for review\x1b[13;3u/resume\r").await;
    tty.until_visible("Sessions · folder (1/").await;
    say(&mut conn, "check finished").await;
    tty.until_visible("check finished").await;
    select_session(&mut tty, "locked.db").await;
    tty.until_visible("Session already open").await;
    drop(writer);
    tty.send(" edited\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        conversation(&req).last(),
        Some(&("user", "hold for review edited"))
    );
    say(&mut conn, "review complete").await;
    tty.until_idle("review complete").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(journal_inputs(&a), ["alpha question", draft.as_str()]);
    assert_eq!(
        journal_inputs(&b),
        [
            "alpha question",
            "beta question",
            "beta work",
            "beta correction edited",
            "last check",
            "hold for review edited"
        ]
    );
}

#[tokio::test]
async fn branch_search_finds_later_lines_and_restores_the_whole_prompt() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("branch", sock.local_addr().unwrap())]);
    let db = home.sessions().join("search.db");
    let prompt = format!("Review · {}\nsrc/parser.rs", "details ".repeat(20));
    for (menu, title) in [("/fork", "Fork session"), ("/tree", "Session tree")] {
        let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
        tty.ready().await;
        if menu == "/fork" {
            tty.send(&format!("\x1b[200~{prompt}\x1b[201~\r")).await;
            let (mut conn, _) = request(&sock).await;
            say(&mut conn, "Reviewed").await;
            tty.until_idle("Reviewed").await;
        }
        tty.send(&format!("{menu}\r")).await;
        tty.until_visible(title).await;
        tty.send("PARSER").await;
        tty.until_frame("matching branch prompt", |s| {
            s.contains("PARSER")
                && s.lines()
                    .any(|l| l.contains('…') && l.contains("parser.rs"))
        })
        .await;
        let screen = tty.parser.screen().contents();
        let selected = screen
            .lines()
            .find(|l| l.contains('›') && l.contains("parser.rs"))
            .unwrap();
        if menu == "/fork" {
            assert!(selected.trim_start().starts_with("› …"), "{selected}");
            assert!(screen.contains("Enter fork and edit"));
        } else {
            assert!(selected.contains(" · …"), "{selected}");
            assert!(screen.contains("Enter open and edit"));
        }
        tty.send("\r").await;
        tty.until_visible("edit the restored prompt").await;
        tty.confirm_draft().await;
        let (mut conn, req) = request(&sock).await;
        assert_eq!(conversation(&req), [("user", prompt.as_str())]);
        say(&mut conn, "Restored").await;
        tty.until_idle("Restored").await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
    assert_eq!(journal_inputs(&db), [prompt]);
}

#[tokio::test]
async fn tree_prompt_does_not_replace_a_parked_tip_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("fork", sock.local_addr().unwrap())]);
    let db = home.sessions().join("tree-src.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    for (prompt, answer) in [("one", "first-answer"), ("two", "second-answer")] {
        tty.send(&format!("{prompt}\r")).await;
        let (mut conn, _) = request(&sock).await;
        say(&mut conn, answer).await;
        tty.until_idle(answer).await;
    }
    tty.send("/fork\r").await;
    tty.until_visible("Fork session (2/2)").await;
    tty.send("\r").await;
    tty.until_visible("Forked session").await;
    let tip = fs::read_dir(home.sessions())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path != &db && path.extension().is_some_and(|ext| ext == "db"))
        .unwrap();
    tty.send("\x15/resume\r").await;
    tty.until_visible("Sessions · folder").await;
    tty.send("\x1b[27uparked draft").await;
    tty.until_visible("parked draft").await;
    // Use history so the unsent draft stays parked behind the command.
    recall_command(&mut tty, "/resume").await;
    select_session(&mut tty, "tree-src.db").await;
    tty.until("second-answer").await;
    tty.send("/tree\r").await;
    tty.until_visible("Session tree").await;
    tty.send("TWO").await;
    tty.until_frame("filtered prompt", |s| {
        s.contains("TWO") && s.contains("· two")
    })
    .await;
    tty.send("\r").await;
    tty.until_visible("Navigated session tree").await;
    tty.send("\x15/resume\r").await;
    select_session(&mut tty, tip.file_name().unwrap().to_str().unwrap()).await;
    tty.until_visible("parked draft").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn clone_keeps_provider_default_while_new_uses_saved_effort() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut base = route("base", sock.local_addr().unwrap());
    save(&cli, vec![base.clone()]);
    let mut tty = Pty::open(&mut cli.cmd(["--session", "source.db"]));
    tty.ready().await;
    tty.send("first\r").await;
    let (mut conn, req) = request(&sock).await;
    assert!(req.get("reasoning_effort").is_none());
    say(&mut conn, "source answer").await;
    tty.until_idle("source answer").await;

    // Saving a preference does not change the active session.
    base.default_effort = Some(ion_ai::Effort::High);
    save(&cli, vec![base]);
    tty.send("/clone\r").await;
    tty.until_visible("Cloned session").await;
    tty.send("branch\r").await;
    let (mut conn, req) = request(&sock).await;
    assert!(
        req.get("reasoning_effort").is_none(),
        "{:?}",
        req.get("reasoning_effort")
    );
    say(&mut conn, "branch answer").await;
    tty.until_idle("branch answer").await;
    tty.send("/new\rfresh\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(req["reasoning_effort"], "high");
    say(&mut conn, "new answer").await;
    tty.until_idle("new answer").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn fork_clone_and_tree_switch_branches() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("fork", sock.local_addr().unwrap())]);
    let db = home.sessions().join("fork-src.db");
    let mut tty = Pty::open(&mut cli.cmd(["--session", db.to_str().unwrap()]));
    tty.ready().await;
    for (prompt, answer) in [("one", "first-answer"), ("two", "second-answer")] {
        tty.send(&format!("{prompt}\r")).await;
        let (mut conn, _) = request(&sock).await;
        say(&mut conn, answer).await;
        tty.until_idle(answer).await;
    }
    tty.send("\x1b[27u\x1b[27u").await;
    tty.until_visible("Fork session (2/2)").await;
    let frame = tty.parser.screen().contents();
    assert!(
        frame.lines().any(|line| line.trim() == "› two")
            && frame.lines().any(|line| line.trim() == "one")
            && frame.contains("Enter fork and edit"),
        "{frame}"
    );
    tty.send("\x1b[27u/fork").await;
    tty.until_visible("/fork").await;
    tty.send("\r").await;
    tty.until_visible("Fork session (2/2)").await;
    tty.send("\x1b[27usource only").await;
    tty.until_visible("source only").await;
    recall_command(&mut tty, "/fork").await;
    tty.until_visible("Fork session (2/2)").await;
    let db_count = |dir: &std::path::Path| {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "db"))
            .count()
    };
    let before = db_count(&home.sessions());
    tty.send("\r").await;
    // The forked session replays its prefix history on install; that
    // replay is the observable switch-complete sync point.
    tty.until("first-answer").await;
    tty.until_frame("fork opens the selected draft", |frame| {
        frame.contains("Forked session") && frame.lines().any(|line| line.trim() == "two")
    })
    .await;
    assert_eq!(db_count(&home.sessions()), before + 1);
    // Branch with a distinct prompt at the same settled prefix. Both choices
    // must remain searchable in /tree even when the newer one has a clone.
    tty.send("\x7f\x7fangent\r").await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        conversation(&req),
        [
            ("user", "one"),
            ("assistant", "first-answer"),
            ("user", "tangent")
        ]
    );
    say(&mut conn, "forked-answer").await;
    tty.until_idle("forked-answer").await;

    let before_clone = db_count(&home.sessions());
    tty.send("/clone\r").await;
    tty.until_visible("Cloned session").await;
    assert_eq!(db_count(&home.sessions()), before_clone + 1);
    tty.send("three\r").await;
    let (mut conn, req) = request(&sock).await;
    let branch = [
        ("user", "one"),
        ("assistant", "first-answer"),
        ("user", "tangent"),
        ("assistant", "forked-answer"),
        ("user", "three"),
    ];
    assert_eq!(conversation(&req), branch);
    say(&mut conn, "clone-answer").await;
    tty.until_idle("clone-answer").await;

    // Tree back to the point before "two": no journal ends there, so a new
    // fork is created from the shared prefix and the prompt is the draft.
    tty.send("/tree\r").await;
    tty.until_visible("Session tree").await;
    // The unfiltered tree already contains these labels. Wait for the
    // filtered selection to be painted before accepting it.
    tty.send("TWO").await;
    tty.until_frame("TWO", |s| s.contains("TWO") && s.contains("· two"))
        .await;
    let before_tree = db_count(&home.sessions());
    tty.send("\r").await;
    tty.until("Navigated session tree").await;
    assert_eq!(db_count(&home.sessions()), before_tree + 1);
    tty.confirm_draft().await;
    let (mut conn, req) = request(&sock).await;
    assert_eq!(
        conversation(&req),
        [
            ("user", "one"),
            ("assistant", "first-answer"),
            ("user", "two")
        ]
    );
    say(&mut conn, "tree-answer").await;
    tty.until_idle("tree-answer").await;

    // The most recently active other tip is the clone, one turn past the fork.
    tty.send("/tree\r").await;
    tty.until_visible("Session tree").await;
    tty.send("BRANCH TIP").await;
    tty.until_frame("BRANCH TIP", |s| {
        s.contains("BRANCH TIP") && s.contains("(branch tip) · tangent → three")
    })
    .await;
    let before_tip = db_count(&home.sessions());
    tty.send("\r").await;
    tty.until("Navigated to the branch tip").await;
    assert_eq!(db_count(&home.sessions()), before_tip);
    tty.send("four\r").await;
    let (mut conn, req) = request(&sock).await;
    let mut tip = branch.to_vec();
    tip.extend([("assistant", "clone-answer"), ("user", "four")]);
    assert_eq!(conversation(&req), tip);
    say(&mut conn, "tip-answer").await;
    tty.until_idle("tip-answer").await;

    tty.send("/resume\r").await;
    select_session(&mut tty, "fork-src.db").await;
    tty.until_visible("source only").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;

    assert_eq!(journal_inputs(&db), ["one", "two"]);
    let forks: Vec<_> = fs::read_dir(home.sessions())
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|ext| ext == "db")
                && path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    name.starts_with("fork-") && name.as_ref() != "fork-src.db"
                }))
            .then_some(path)
        })
        .collect();
    // Source + fork + clone + tree-back fork; tip navigation reused one.
    assert_eq!(forks.len(), 3, "{forks:?}");

    let mut narrow = Pty::sized(
        &mut cli.cmd(["--session", db.to_str().unwrap()]),
        None,
        40,
        24,
    );
    narrow.ready().await;
    narrow.until_visible("second-answer").await;
    narrow.send("/tree\r").await;
    narrow
        .until_frame("divergence before the clipped ID", |s| {
            s.contains("Session tree") && s.contains("(branch tip) · tangent")
        })
        .await;
    narrow.send("\x1b[27u/quit\r").await;
    narrow.done().await;
}
