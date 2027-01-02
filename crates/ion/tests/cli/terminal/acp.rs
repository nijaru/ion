use super::{
    sessions::{request, say},
    *,
};

struct Peer(Cli);

impl Peer {
    fn new() -> Self {
        let cli = Cli::new();
        fs::create_dir(cli.home()).unwrap();
        let executable = cli.path().join("agy");
        fs::write(&executable, include_str!("peer.py")).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("python3"))
            .find(|p| p.is_file())
            .unwrap();
        std::os::unix::fs::symlink(python, cli.path().join("python3")).unwrap();
        let config = json!({"acp":[{"id":"lab", "command":[executable,"lab"]},{"id":"antigravity"}],"ui":{"show_thinking":true}});
        fs::write(cli.home().join("config.json"), config.to_string()).unwrap();
        Self(cli)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = self.0.cmd(args);
        cmd.env_clear()
            .env("HOME", self.0.user_home())
            .env("ION_HOME", self.0.home())
            .env("PATH", self.0.path())
            .env("TERM", "xterm-256color")
            .env("LAB_API_KEY", "fixture");
        cmd
    }

    fn messages(&self, method: &str) -> Vec<Value> {
        fs::read_to_string(self.0.home().join("wire"))
            .unwrap()
            .lines()
            .map(decode)
            .filter(|v| v["method"] == method)
            .map(|v| v["params"].clone())
            .collect()
    }
}

#[tokio::test]
async fn ambient_agy_does_not_suppress_login_or_enroll_a_peer() {
    let peer = Peer::new();
    fs::remove_file(peer.0.home().join("config.json")).unwrap();
    let listing = success(run(&mut peer.cmd(&["models", "--json", "--refresh-acp"])).await);
    assert!(decode(&listing).get("acp_providers").is_none());
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.reply_cursor().await;
    tty.until_visible("Providers").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("no model").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!peer.0.home().join("listed").exists());
    assert!(!peer.0.home().join("wire").exists());
}

#[tokio::test]
async fn cold_picker_and_cycle_never_start_agents_or_listing_commands() {
    let peer = Peer::new();
    success(
        run(&mut peer.cmd(&["use", "local", "one", "--endpoint", "http://127.0.0.1:1/v1"])).await,
    );
    success(run(&mut peer.cmd(&["use", "local", "two"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("\x0c").await;
    tty.until_model_row("two", "local").await;
    tty.send("\x1b[27u\x10").await;
    tty.until_visible("Model: local/one").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!peer.0.home().join("listed").exists());
    assert!(!peer.0.home().join("wire").exists());
}

#[tokio::test]
async fn unknown_efforts_stay_at_peer_default_until_the_model_is_selected() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    let home = IonHome::new(peer.0.home());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.set_acp_effort("lab/two", Some(Effort::XHigh));
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session", "--model", "lab/one"]));
    tty.ready().await;
    tty.send("\x0ctwo").await;
    tty.until_model_row("two", "lab").await;
    tty.send("\r").await;
    tty.until_visible("Model: lab/two").await;
    tty.send("\x1b[Z").await;
    tty.until_visible("No confirmed thinking levels").await;
    assert!(!tty.parser.screen().contents().contains("xhigh"));
    tty.send("first\r").await;
    tty.until_idle("two:low finished").await;
    tty.send("\x1b[Z").await;
    tty.until_frame("only confirmed levels", |s| {
        s.contains("Shift+Tab cycle")
            && s.lines().any(|line| line.trim() == "low")
            && s.lines().any(|line| line.trim() == "high")
            && !s.contains("medium")
    })
    .await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn stale_effort_rejection_updates_choices_and_resets_the_next_prompt() {
    // A peer can withdraw a choice in its live listing or refuse an
    // advertised value when Ion tries to set it.
    for refusal in ["low-only", "reject-high"] {
        let peer = Peer::new();
        success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
        let home = IonHome::new(peer.0.home());
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.set_acp_effort("lab/one", Some(Effort::High));
            Ok(())
        })
        .unwrap();
        fs::write(peer.0.home().join(refusal), "").unwrap();
        let mut tty =
            Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session", "--model", "lab/one"]));
        tty.ready().await;
        tty.send("rejected\r").await;
        tty.until_idle("reset to provider default").await;
        assert!(peer.messages("session/prompt").is_empty());
        tty.send("\x1b[Z").await;
        tty.until_frame("corrected choices before any successful prompt", |s| {
            s.contains("Shift+Tab cycle")
                && s.contains("low")
                && s.contains("saved high unavailable")
        })
        .await;
        tty.send("\x1b[27unext\r").await;
        tty.until_idle("one:low finished").await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(peer.messages("session/prompt").len(), 1);
    }
}

#[tokio::test]
async fn connected_cycle_uses_live_options_without_a_probe() {
    let peer = Peer::new();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session", "--model", "lab/one"]));
    tty.ready().await;
    tty.send("live models\r").await;
    tty.until_idle("one:low finished").await;
    tty.cycle_thinking().await;
    tty.until_visible("Thinking level: low").await;
    tty.send("\x10").await;
    tty.until_visible("Model: lab/three").await;
    tty.send("next\r").await;
    tty.until_idle("three:low finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(peer.messages("session/new").len(), 1);
    assert!(!peer.0.home().join("listed").exists());
}

#[tokio::test]
async fn picker_uses_cached_efforts_and_reviews_a_streaming_turn() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("\x0cneon").await;
    tty.until_frame("external badge and detail", |s| {
        s.lines().any(|line| {
            line.contains("neon") && line.contains("antigravity") && line.contains("ACP")
        }) && s.contains("External ACP agent · peer tools")
    })
    .await;
    tty.send("\x1b[C").await;
    tty.until_frame("advertised levels", |s| {
        s.contains("low") && s.contains("high") && !s.contains("medium")
    })
    .await;
    tty.send("\x1b[27u").await;
    tty.until_model_row("neon", "antigravity").await;
    tty.send("\x06").await;
    tty.until_visible("Ctrl+F unfavorite").await;
    tty.send("\r").await;
    tty.until_visible("Thinking (").await;
    tty.send("\r").await;
    tty.until_visible("Model: antigravity/neon").await;
    tty.cycle_thinking().await;
    tty.until_visible("Thinking level: low").await;
    tty.send("/thinking high\r").await;
    tty.until_visible("Thinking level: high").await;
    tty.send("review\r").await;
    tty.until_frame("peer updates and pending approval", |s| {
        s.contains("peer reasoning")
            && s.contains("peer streaming")
            && s.contains("echo observed")
            && s.contains("Alt+R review · acp")
    })
    .await;
    tty.send("\x1br").await;
    tty.until_frame("Review", |s| {
        s.contains("Review") && s.contains("requested.txt") && s.contains("Allow once")
    })
    .await;
    tty.send("\x1b[B").await;
    tty.until_visible("› Deny").await;
    tty.send("\x1b[B").await;
    tty.until_visible("› Allow once").await;
    tty.send("\r").await;
    tty.until_idle("approved").await;
    tty.cycle_thinking().await;
    tty.until_visible("Thinking level: default").await;
    tty.send("reset\r").await;
    tty.until_idle("neon:low finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let cfg = IonHome::new(peer.0.home()).load().unwrap();
    assert_eq!(cfg.enabled_models, ["antigravity/neon"]);
    assert_eq!(cfg.last_model.as_deref(), Some("antigravity/neon"));
    assert!(cfg.providers.is_empty());
    assert!(
        peer.messages("session/set_config_option")
            .iter()
            .any(|v| v["configId"] == "thought_level" && v["value"] == "high")
    );
}

#[tokio::test]
async fn cached_favorites_reorder_and_select_a_variant_only_family() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    success(run(&mut peer.cmd(&["use", "lab", "one"])).await);
    let home = IonHome::new(peer.0.home());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.enabled_models = vec!["lab/one".into(), "antigravity/carbon".into()];
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("\x0c").await;
    tty.until_visible("Alt+↑↓ reorder").await;
    tty.send("\x1b[1;3B").await;
    tty.until_frame("active peer stays first after reordering", |s| {
        s.contains("Model (1/4)") && s.contains("Favorites reordered")
    })
    .await;
    assert_eq!(
        home.load().unwrap().enabled_models,
        ["antigravity/carbon", "lab/one"]
    );
    tty.send("\x1b[27u/model antigravity/carbon:low\r").await;
    tty.until_visible("Model: antigravity/carbon").await;
    tty.send("first\r").await;
    tty.until_idle("carbon-low:low finished").await;
    tty.send("/thinking high\r").await;
    tty.until_visible("Thinking level: high").await;
    tty.send("second\r").await;
    tty.until_idle("carbon-high:low finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let selections = peer.messages("session/set_config_option");
    assert_eq!(selections.len(), 2);
    assert!(selections.iter().all(|p| p["configId"] == "engine"));
    assert_eq!(
        home.load().unwrap().default_model.as_deref(),
        Some("lab/one")
    );
}

#[tokio::test]
async fn providers_browse_switch_in_place_cancel_and_preserve_draft() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("/providers\r").await;
    tty.until_frame("peer auth", |s| {
        s.contains("lab") && s.contains("ACP peer") && s.contains("CLI auth via agy")
    })
    .await;
    tty.send("lab\r").await;
    tty.until_visible("Browse models").await;
    assert!(!tty.parser.screen().contents().contains("Save API key"));
    tty.send("\r").await;
    // Pinning can reorder a catalog still being refreshed. A replacement
    // correctly revokes confirmation until the new selection is painted.
    tty.until_frame("settled lab models", |s| {
        model_row(s, "one", "lab") && !s.contains("(loading)")
    })
    .await;
    tty.send("one\x13").await;
    tty.until_visible("Default model: lab/one").await;
    assert!(peer.messages("session/prompt").is_empty());
    tty.send("\r").await;
    tty.until_visible("Thinking (").await;
    tty.send("\r").await;
    tty.until_visible("Model: lab/one").await;
    tty.send("first\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("/model lab/two:high\r").await;
    tty.until_visible("Model: lab/two").await;
    // Explicit levels can be tried live, but unknown capabilities cannot be saved.
    assert_eq!(
        IonHome::new(peer.0.home())
            .load()
            .unwrap()
            .acp_effort("lab/two"),
        None
    );
    tty.send("second\r").await;
    tty.until_idle("two:high finished").await;
    for (i, key) in ["\x1b[27u", "\x03"].into_iter().enumerate() {
        tty.send("stall\r").await;
        tty.until_frame("stalled peer", |s| {
            s.matches("waiting for stop").count() == i + 1 && s.contains("Working")
        })
        .await;
        let draft = format!("preserved draft {i}");
        tty.send(&draft).await;
        tty.until_visible(&draft).await;
        tty.send(key).await;
        tty.until_frame("cancelled with draft", |s| {
            s.contains(&draft)
                && s.matches("Turn stopped").count() == i + 1
                && !s.contains(" Stopping")
                && !s.contains("Finishing…")
        })
        .await;
        tty.send("\x15").await;
    }
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(peer.messages("session/cancel").len(), 2);
    assert_eq!(
        peer.messages("session/new")
            .iter()
            .filter(
                |m| Path::new(m["cwd"].as_str().unwrap()) == peer.0.path().canonicalize().unwrap()
            )
            .count(),
        1
    );
    assert_eq!(
        IonHome::new(peer.0.home())
            .load()
            .unwrap()
            .default_model
            .as_deref(),
        Some("lab/one")
    );
}

#[tokio::test]
async fn resume_peer_after_a_different_default_and_save_effort() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    success(run(&mut peer.cmd(&["--model", "lab/one", "--prompt", "original question"])).await);
    success(run(&mut peer.cmd(&["use", "antigravity", "neon"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen"]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("original question").await;
    tty.send("\r").await;
    tty.until_idle("one:low finished").await;
    tty.cycle_thinking().await;
    tty.until_visible("Thinking level: low").await;
    tty.send("/thinking\r").await;
    tty.until_visible("› low").await;
    tty.send("\x1b[B\x13").await;
    tty.until_frame("saved effort", |s| {
        s.lines()
            .any(|line| line.contains("high") && line.contains("default"))
    })
    .await;
    tty.send("\r").await;
    tty.until_visible("Thinking level: high").await;
    tty.send("resume answer\r").await;
    tty.until_idle("one:high finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(peer.messages("session/load").len(), 1);
    let cfg = IonHome::new(peer.0.home()).load().unwrap();
    assert_eq!(cfg.acp_effort("lab/one"), Some(Effort::High));
    assert_eq!(cfg.default_model.as_deref(), Some("antigravity/neon"));
}

#[tokio::test]
async fn restricted_launch_cannot_start_a_peer() {
    let peer = Peer::new();
    for flags in [
        &["--read-only"][..],
        &["--workspace-write"],
        &["--no-tools"],
        &["--tools", "read"],
        &["--tools", "+grep,-bash"],
        &["--exclude-tools", "bash"],
    ] {
        let out = run(peer
            .cmd(flags)
            .args(["--model", "lab/one", "--prompt", "blocked"]))
        .await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("require full access"));
    }
    // Review is terminal-only. Exercise peer policy, not the print-mode flag check.
    let tty = Pty::open(
        peer.cmd(&["--review-bash", "--model", "lab/one", "blocked"])
            .stderr(Stdio::piped()),
    );
    let out = timeout(WAIT, tty.child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("require full access"));
    assert!(!peer.0.home().join("wire").exists());
}

#[tokio::test]
async fn configured_bridge_uses_the_cli_workspace_selection() {
    let peer = Peer::new();
    IonHome::new(peer.0.home())
        .update_config::<_, ConfigError>(|cfg| {
            cfg.acp[0].tool_bridge = true;
            cfg.default_tools = vec!["edit".into(), "write".into()];
            Ok(())
        })
        .unwrap();
    for (flags, expected) in [
        (&["--read-only"][..], "find,grep,ls,read"),
        (&["--workspace-write", "--exclude-tools", "write"], "edit"),
        (&["--full-access", "--tools", "read,write"], "read,write"),
        (&["--no-tools"], ""),
    ] {
        let out = success(
            run(peer
                .cmd(flags)
                .args(["--no-session", "--model", "lab/one", "--prompt", "bridge"]))
            .await,
        );
        assert!(out.contains(&format!("ion tools: {expected}\n")), "{out}");
    }
}

#[tokio::test]
async fn worktree_peer_runs_in_the_selected_checkout() {
    let peer = Peer::new();
    let repo = crate::worktree::repo(peer.0.path());
    let mut cmd = peer.cmd(&[
        "--worktree",
        "--cwd",
        "repo/packages/foo",
        "--model",
        "lab/one",
        "--prompt",
        "go",
    ]);
    cmd.env("PATH", std::env::var_os("PATH").unwrap());
    success(run(&mut cmd).await);
    let requests = peer.messages("session/new");
    assert_eq!(requests.len(), 1);
    let cwd = Path::new(requests[0]["cwd"].as_str().unwrap());
    assert!(cwd.starts_with(peer.0.home().join("worktrees").canonicalize().unwrap()));
    assert!(cwd.ends_with("packages/foo"));
    assert!(cwd.join("AGENTS.md").exists());
    assert!(!cwd.starts_with(repo.canonicalize().unwrap()));
}

#[tokio::test]
async fn handoff_stays_in_dirty_worktree_and_never_sends_a_draft() {
    let peer = Peer::new();
    crate::worktree::repo(peer.0.path());
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    std::os::unix::fs::symlink(git, peer.0.path().join("git")).unwrap();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    fs::remove_file(peer.0.home().join("wire")).unwrap();
    let mut tty = Pty::open(&mut peer.cmd(&[
        "--worktree",
        "--cwd",
        "repo/packages/foo",
        "--fullscreen",
        "--agent",
        "lab",
        "--model",
        "one",
    ]));
    tty.ready().await;
    tty.send("source question\r").await;
    tty.until_idle("one:low finished").await;
    let cwd = PathBuf::from(peer.messages("session/new")[0]["cwd"].as_str().unwrap());
    assert!(cwd.ends_with("packages/foo"));
    fs::write(cwd.join("dirty.txt"), "kept").unwrap();
    tty.send("parked draft\x0cneon").await;
    tty.until_visible("External ACP agent · peer tools").await;
    tty.send("\r").await;
    tty.until_visible("Thinking (").await;
    tty.send("\r").await;
    tty.until_visible("Continue with recent context").await;
    tty.send("\x1b[F\r").await;
    tty.until_frame("start empty", |s| {
        s.contains("Model: antigravity/neon")
            && !s.contains("source question")
            && !s.contains("parked draft")
    })
    .await;
    assert_eq!(peer.messages("session/prompt").len(), 1);
    tty.send("fresh request\r").await;
    tty.until_idle("neon:low finished").await;
    assert_eq!(
        peer.messages("session/prompt")[1]["prompt"],
        json!([{"type":"text","text":"fresh request"}])
    );
    tty.send("/agent lab\r").await;
    tty.until_visible("Continue with recent context").await;
    tty.send("\x1b[H\r").await;
    tty.until_visible("ACP · lab/default").await;
    assert_eq!(peer.messages("session/prompt").len(), 2);
    tty.send("last request\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let prompts = peer.messages("session/prompt");
    assert_eq!(prompts.len(), 3);
    assert!(
        prompts[2]["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .contains("fresh request")
    );
    assert!(
        !prompts
            .iter()
            .any(|p| p.to_string().contains("parked draft"))
    );
    let sessions = peer.messages("session/new");
    assert_eq!(sessions.len(), 3);
    assert!(
        sessions
            .iter()
            .all(|s| Path::new(s["cwd"].as_str().unwrap()) == cwd)
    );
    assert_eq!(fs::read_to_string(cwd.join("dirty.txt")).unwrap(), "kept");
    assert_eq!(
        fs::read_dir(peer.0.home().join("worktrees"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn handoff_persists_a_discovered_connection_for_resume() {
    let peer = Peer::new();
    let sock = listen().await;
    let home = IonHome::new(peer.0.home());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.update_route(route("seed", sock.local_addr().unwrap()));
        cfg.default_model = Some("lab/one".into());
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen"]));
    tty.ready().await;
    tty.send("source question\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("\x0cnewcomer").await;
    let mut conn = model_list_request(&sock, false).await;
    let body = json!({"data":[{"id":"newcomer","meta":{"n_ctx":123456}}]}).to_string();
    conn.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tty.until_model_row("newcomer", "local").await;
    assert!(home.load().unwrap().route("local", "newcomer").is_none());
    tty.send("\r").await;
    tty.until_visible("Continue with recent context").await;
    tty.send("\x1b[H\r").await;
    tty.until_visible("Model: local/newcomer").await;
    let saved = home.load().unwrap().route("local", "newcomer").unwrap();
    assert_eq!(saved.reported_context_window, Some(123456));
    tty.send("/quit\r").await;
    tty.done().await;
    let path = fs::read_dir(home.sessions())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.extension().is_some_and(|e| e == "db")
                && ion_session::SqliteHistory::open(p)
                    .unwrap()
                    .reopen_state()
                    .unwrap()
                    .identity()
                    .model
                    .is_some_and(|m| m.model.0 == "newcomer")
        })
        .unwrap();
    let mut cmd = peer.cmd(&["--session", path.to_str().unwrap(), "--prompt", "follow up"]);
    let serve = async {
        let (mut conn, req) = request(&sock).await;
        assert_eq!(req["model"], "newcomer");
        assert!(req["messages"].to_string().contains("source question"));
        say(&mut conn, "resumed").await;
    };
    let (out, ()) = tokio::join!(run(&mut cmd), serve);
    assert_eq!(success(out).trim(), "resumed");
}

#[tokio::test]
async fn empty_agent_switch_is_direct_and_agent_ion_ignores_a_pinned_peer() {
    let peer = Peer::new();
    success(
        run(&mut peer.cmd(&["use", "local", "one", "--endpoint", "http://127.0.0.1:1/v1"])).await,
    );
    success(run(&mut peer.cmd(&["use", "lab", "two"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session", "--agent", "ion"]));
    tty.reply_cursor().await;
    tty.until_visible("local/one").await;
    tty.send("/agent lab\r").await;
    tty.until_visible("ACP · lab/two").await;
    tty.send("/agent ion\r").await;
    tty.until_visible("Model: local/one").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!peer.0.home().join("wire").exists());
}

#[tokio::test]
async fn cold_resume_refuses_a_replacement_peer_before_launch() {
    let peer = Peer::new();
    let flags = ["--session", "owned.db", "--model", "lab/one", "-p", "first"];
    success(run(&mut peer.cmd(&flags)).await);
    let home = IonHome::new(peer.0.home());
    let before = fs::read(home.path().join("wire")).unwrap();
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp[0].command.push("replacement".into());
        Ok(())
    })
    .unwrap();
    for args in [&flags[..], &["--session", "owned.db", "-p", "next"]] {
        let out = run(&mut peer.cmd(args)).await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("destination changed"));
        assert_eq!(fs::read(home.path().join("wire")).unwrap(), before);
    }
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp[0].command.pop();
        Ok(())
    })
    .unwrap();
    success(run(&mut peer.cmd(&["--session", "owned.db", "-p", "next"])).await);
    assert_eq!(peer.messages("session/load").len(), 1);
}

#[tokio::test]
async fn continue_and_rpc_reject_native_peer_role_changes_before_dispatch() {
    for start_native in [true, false] {
        let peer = Peer::new();
        let sock = listen().await;
        let mut native = route("one", sock.local_addr().unwrap());
        native.provider = "lab".into();
        let home = IonHome::new(peer.0.home());
        let configured = home.load().unwrap();
        let set_role = |is_native| {
            home.update_config::<_, ConfigError>(|cfg| {
                *cfg = if is_native {
                    Config::default()
                } else {
                    configured.clone()
                };
                if is_native {
                    cfg.select_route(native.clone());
                }
                Ok(())
            })
            .unwrap();
        };
        set_role(start_native);
        let mut launch = peer.cmd(&["--model", "lab/one", "-p", "prior"]);
        if start_native {
            let (out, ()) = tokio::join!(run(&mut launch), async {
                let (mut conn, _) = request(&sock).await;
                say(&mut conn, "done").await;
            });
            success(out);
        } else {
            success(run(&mut launch).await);
        }
        let db = fs::read_dir(home.sessions())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|s| s == "db"))
            .unwrap();
        let before = fs::read(home.path().join("wire")).ok();
        let rev = ion_session::SqliteHistory::open(&db)
            .unwrap()
            .rev()
            .unwrap();
        set_role(!start_native);
        for args in [
            &["-c", "-p", "next"][..],
            &["rpc", "--session", db.to_str().unwrap()],
        ] {
            let mut cmd = peer.cmd(args);
            let out = tokio::select! {
                out = run(&mut cmd) => out,
                _ = sock.accept() => panic!("sent to the replacement native provider"),
            };
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("destination changed"),
                "{out:?}"
            );
            assert_eq!(fs::read(home.path().join("wire")).ok(), before);
            assert_eq!(
                ion_session::SqliteHistory::open(&db)
                    .unwrap()
                    .rev()
                    .unwrap(),
                rev
            );
        }
    }
}

#[tokio::test]
async fn agent_management_rejects_a_replaced_listing_command() {
    for keys in ["\x1b[B\x1b[B\r", "\x1b[F\r"] {
        let peer = Peer::new();
        let home = IonHome::new(peer.0.home());
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.acp.retain(|p| p.id == "lab");
            cfg.select_route(route("native", "127.0.0.1:1"));
            Ok(())
        })
        .unwrap();
        let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
        tty.ready().await;
        tty.send("/agent\r").await;
        tty.until_visible("lab · ACP").await;
        tty.send("\x1b[B\x1b[C").await;
        tty.until_visible("Refresh models").await;
        let marker = home.path().join("replacement");
        home.update_config::<_, ConfigError>(|cfg| {
            cfg.acp[0].models_command = Some(vec![
                "python3".into(),
                "-c".into(),
                "import pathlib,sys; pathlib.Path(sys.argv[1]).touch()".into(),
                marker.display().to_string(),
            ]);
            Ok(())
        })
        .unwrap();
        let expected = home.load().unwrap().acp;
        tty.send(keys).await;
        tty.until_visible("Agent configuration changed").await;
        assert!(!marker.exists());
        assert_eq!(home.load().unwrap().acp, expected);
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn refresh_reports_a_peer_replaced_while_listing() {
    let peer = Peer::new();
    let home = IonHome::new(peer.0.home());
    let gate = listen().await;
    let port = gate.local_addr().unwrap().port();
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp.retain(|p| p.id == "lab");
        cfg.select_route(route("native", "127.0.0.1:1"));
        cfg.acp[0].models_command = Some(vec!["python3".into(), "-c".into(),
            format!("import socket; s=socket.create_connection(('127.0.0.1',{port})); s.recv(1); print('old\\tOld listing')")]);
        Ok(())
    }).unwrap();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("/agent\r").await;
    tty.until_visible("lab · ACP").await;
    tty.send("\x1b[B\x1b[C").await;
    tty.until_visible("Refresh models").await;
    tty.send("\x1b[B\x1b[B\r").await;
    let (listing, _) = tokio::time::timeout(std::time::Duration::from_secs(5), gate.accept())
        .await
        .unwrap()
        .unwrap();
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp[0].models_command = None;
        Ok(())
    })
    .unwrap();
    drop(listing);
    tty.until_visible("Agent configuration changed").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let models = success(run(&mut peer.cmd(&["models", "--json"])).await);
    assert!(!models.contains("lab/old"));
}

#[tokio::test]
async fn agent_menu_rejects_a_command_replaced_after_display() {
    let peer = Peer::new();
    let home = IonHome::new(peer.0.home());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp.retain(|p| p.id == "lab");
        cfg.select_route(route("native", "127.0.0.1:1"));
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("/agent\r").await;
    tty.until_visible("lab · ACP").await;
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp[0].command.push("replacement".into());
        Ok(())
    })
    .unwrap();
    tty.send("\x1b[B\r").await;
    tty.until_visible("Agent command changed").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(!home.path().join("wire").exists());
}

#[tokio::test]
async fn agent_with_a_changed_command_requires_handoff_even_with_the_same_name() {
    let peer = Peer::new();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--agent", "lab", "--model", "one"]));
    tty.ready().await;
    tty.send("source question\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("/agent lab\r").await;
    tty.until_visible("Already using lab").await;

    IonHome::new(peer.0.home())
        .update_config::<_, ConfigError>(|cfg| {
            cfg.acp
                .iter_mut()
                .find(|p| p.id == "lab")
                .unwrap()
                .command
                .push("changed".into());
            Ok(())
        })
        .unwrap();
    tty.send("/agent lab\r").await;
    tty.until_visible("Continue with recent context").await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
    assert_eq!(peer.messages("session/new").len(), 1);
}

#[tokio::test]
async fn cycle_stays_within_the_current_owner() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    fs::remove_file(peer.0.home().join("wire")).unwrap();
    let sock = listen().await;
    success(
        run(&mut peer.cmd(&[
            "use",
            "local",
            "native",
            "--endpoint",
            &format!("http://{}/v1", sock.local_addr().unwrap()),
        ]))
        .await,
    );
    success(run(&mut peer.cmd(&["use", "local", "alternate"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&[
        "--fullscreen",
        "--no-session",
        "--model",
        "local/native",
        "--models",
        "local/native,lab/two,antigravity/neon,local/alternate,lab/one",
    ]));
    tty.ready().await;
    tty.send("start\r").await;
    let (mut first, req) = request(&sock).await;
    assert_eq!(req["model"], "native");
    say(&mut first, "native context").await;
    tty.until_idle("native context").await;
    tty.send("\x10").await;
    tty.until_visible("Model: local/alternate").await;
    assert!(!peer.0.home().join("wire").exists());
    tty.send("/model lab/two\r").await;
    tty.until_frame("one handoff choice", |s| {
        s.contains("Continue with recent context")
            && s.contains("Start empty")
            && s.contains("Esc cancel")
    })
    .await;
    tty.send("\t").await;
    tty.until_visible("Assistant: native context").await;
    tty.send("\x1b[27u").await;
    tty.until_frame("cancel keeps owner", |s| {
        s.contains("alternate") && !s.contains("Start empty")
    })
    .await;
    assert!(!peer.0.home().join("wire").exists());
    tty.send("/model lab/two\r").await;
    tty.until_visible("Continue with recent context").await;
    tty.send("\x1b[H\r").await;
    tty.until_visible("Model: lab/two").await;
    assert!(!peer.0.home().join("wire").exists());
    tty.send("continue\r").await;
    tty.until_idle("two:low finished").await;
    assert!(
        peer.messages("session/prompt")[0]["prompt"]
            .to_string()
            .contains("native context")
    );
    tty.send("\x10").await;
    tty.until_visible("Model: lab/one").await;
    tty.send("/model local/native\r").await;
    tty.until_visible("Continue with recent context").await;
    tty.send("\x1b[H\r").await;
    tty.until_visible("Model: local/native").await;
    tty.send("back\r").await;
    let (mut last, req) = request(&sock).await;
    assert_eq!(req["model"], "native");
    assert!(req["messages"].to_string().contains("two:low finished"));
    say(&mut last, "back on native").await;
    tty.until_idle("back on native").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn explicit_setup_refresh_disable_preserves_native_default() {
    let peer = Peer::new();
    let home = IonHome::new(peer.0.home());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.acp.retain(|p| p.id == "lab");
        Ok(())
    })
    .unwrap();
    success(
        run(&mut peer.cmd(&["use", "local", "one", "--endpoint", "http://127.0.0.1:1/v1"])).await,
    );
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("\x0cantigravity").await;
    tty.until_visible("Set up Antigravity with /agent").await;
    tty.send("\x03/agent\r").await;
    tty.until_visible("Antigravity (Set up)").await;
    assert!(!peer.0.home().join("listed").exists());
    fs::write(peer.0.home().join("signed-out"), "").unwrap();
    tty.send("antigravity\r").await;
    tty.until_visible("Sign in with agy first").await;
    assert_eq!(home.load().unwrap().acp.len(), 1);
    fs::remove_file(peer.0.home().join("signed-out")).unwrap();
    tty.send("/agent\r").await;
    tty.until_visible("Antigravity (Set up)").await;
    tty.send("antigravity\r").await;
    tty.until_visible("Antigravity enabled").await;
    let cfg = home.load().unwrap();
    assert_eq!(cfg.acp.len(), 2);
    assert_eq!(cfg.default_model.as_deref(), Some("local/one"));
    assert_eq!(Path::new(&cfg.acp[1].command[0]), peer.0.path().join("agy"));
    fs::remove_file(peer.0.home().join("listed")).unwrap();
    tty.send("antigravity\x1b[C").await;
    tty.until_visible("Refresh models").await;
    tty.send("\x1b[B\x1b[B\r").await;
    tty.until_visible("Refreshed antigravity models").await;
    assert!(peer.0.home().join("listed").exists());
    tty.send("antigravity\x1b[C").await;
    tty.until_visible("Disable agent").await;
    tty.send("\x1b[F\r").await;
    tty.until_visible("Disabled antigravity").await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
    let cfg = home.load().unwrap();
    assert_eq!(cfg.acp.len(), 1);
    assert_eq!(cfg.default_model.as_deref(), Some("local/one"));
    assert!(!peer.0.home().join("wire").exists());
}

#[tokio::test]
async fn restricted_picker_explains_why_peer_cannot_run() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    success(
        run(&mut peer.cmd(&["use", "local", "one", "--endpoint", "http://127.0.0.1:1/v1"])).await,
    );
    success(run(&mut peer.cmd(&["use", "antigravity", "neon"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--workspace-write", "--no-session"]));
    tty.reply_cursor().await;
    tty.until_visible("ACP peer requires full access").await;
    tty.send("\x0cneon").await;
    tty.until_frame("policy", |s| {
        s.contains("ACP peer requires full access")
            && s.contains("External ACP agent · peer tools")
            && s.contains("unavailable")
            && !s.contains("/login")
    })
    .await;
    tty.send("\r\x03/quit\r").await;
    tty.done().await;
    assert!(peer.messages("session/prompt").is_empty());
}

#[tokio::test]
async fn agent_only_resume_keeps_the_saved_peer_model_after_default_changes() {
    let peer = Peer::new();
    success(run(&mut peer.cmd(&["use", "lab", "two"])).await);
    success(run(&mut peer.cmd(&["--session", "agent.db", "--prompt", "first"])).await);
    success(run(&mut peer.cmd(&["use", "lab", "one"])).await);
    let output = success(
        run(&mut peer.cmd(&[
            "--session",
            "agent.db",
            "--agent",
            "lab",
            "--prompt",
            "again",
        ]))
        .await,
    );
    assert_eq!(output.trim(), "two:low finished");
    assert_eq!(peer.messages("session/load").len(), 1);
}

#[tokio::test]
async fn offline_operator_settlement_preserves_peer_binding_without_starting_the_peer() {
    for bound in [false, true] {
        let peer = Peer::new();
        let home = IonHome::new(peer.0.home());
        success(run(&mut peer.cmd(&["use", "lab", "two"])).await);
        let path = home.sessions().join("operator.db");
        let db = path.to_str().unwrap();
        if bound {
            success(run(&mut peer.cmd(&["--session", db, "--prompt", "first"])).await);
            fs::remove_file(peer.0.home().join("wire")).unwrap();
        }
        super::recovery::lost_operator(&peer.0, &home, false).await;
        let history = ion_session::SqliteHistory::open(&path).unwrap();
        let before = history.reopen_state().unwrap().identity();
        assert_eq!(before.agent.is_some(), bound);
        let out = run(&mut peer.cmd(&[
            "--session",
            db,
            "--no-tools",
            "--recover-turn",
            "-p",
            "dependent",
        ]))
        .await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("outcome unknown"));
        let after = history.reopen_state().unwrap().identity();
        assert_eq!(after.cut, ion_session::sqlite::ReopenCut::Idle);
        assert_eq!(after.agent, before.agent);
        assert_eq!(after.model, before.model);
        assert!(!peer.0.home().join("wire").exists());
        assert_eq!(fs::read(peer.0.path().join("effects")).unwrap(), b"x");
    }
}

#[tokio::test]
async fn headless_peer_ignores_a_broken_native_summary_route() {
    let peer = Peer::new();
    IonHome::new(peer.0.home())
        .update_config::<_, ConfigError>(|cfg| {
            cfg.compaction.model = Some("not-a-route".into());
            Ok(())
        })
        .unwrap();
    let output = success(run(&mut peer.cmd(&["--model", "lab/one", "--prompt", "hello"])).await);
    assert_eq!(output.trim(), "one:low finished");
}

#[tokio::test]
async fn stale_cached_effort_choices_do_not_veto_live_selection() {
    let peer = Peer::new();
    fs::write(peer.0.home().join("low-only"), "").unwrap();
    success(run(&mut peer.cmd(&["models", "--refresh-acp"])).await);
    fs::remove_file(peer.0.home().join("low-only")).unwrap();
    let output =
        success(run(&mut peer.cmd(&["--model", "lab/one:high", "--prompt", "hello"])).await);
    assert_eq!(output.trim(), "one:high finished");
}

#[tokio::test]
async fn agent_flag_and_controls_show_external_ownership() {
    let peer = Peer::new();
    let printed = success(
        run(&mut peer.cmd(&["--agent", "lab", "--model", "two", "--prompt", "first"])).await,
    );
    assert_eq!(printed.trim(), "two:low finished");
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--agent", "lab", "--no-session"]));
    tty.reply_cursor().await;
    tty.until_visible("ACP · lab/default").await;
    assert!(!tty.parser.screen().contents().contains("manual"));
    tty.send("/settings\r").await;
    tty.until_visible("Managed by ACP peer").await;
    tty.send("auto-compaction").await;
    tty.until_frame("locked compaction", |s| {
        s.contains("Auto-compaction") && s.contains("Managed by ACP peer") && s.contains("Locked")
    })
    .await;
    tty.send("\x03/compact\r").await;
    tty.until_visible("lab manages its own context").await;
    tty.send("change\r").await;
    tty.until_idle("one:low finished").await;
    // lab/default follows the live session's current model, lab/one.
    tty.cycle_thinking().await;
    tty.until_visible("Thinking level: low").await;
    tty.send("/changes\r").await;
    tty.until_frame("unverified", |s| {
        s.contains("Agent-reported") && s.contains("reported.txt")
    })
    .await;
    tty.send("\x1b[27u/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn failed_load_offers_history_or_explicit_new_conversation() {
    let peer = Peer::new();
    success(
        run(&mut peer.cmd(&[
            "--session",
            "original.db",
            "--agent",
            "lab",
            "--model",
            "one",
            "--prompt",
            "original",
        ]))
        .await,
    );
    for (error, message) in [
        ("-32000", "Sign in with lab first"),
        ("-32002", "Saved session not found"),
        ("unsupported", "Resume unsupported"),
    ] {
        fs::write(
            peer.0.home().join(if error == "unsupported" {
                "unsupported"
            } else {
                "load-error"
            }),
            error,
        )
        .unwrap();
        let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--session", "original.db"]));
        tty.ready().await;
        tty.send("try again\r").await;
        if error == "-32000" {
            tty.until_idle(message).await;
        } else {
            tty.until_frame(message, |s| {
                s.contains(message)
                    && s.contains("View history")
                    && s.contains("Continue with recent context")
                    && s.contains("Start empty")
            })
            .await;
            if error == "unsupported" {
                tty.send("\x1b[B").await;
                tty.until_visible("› View history").await;
                tty.send("\x1b[B\r").await;
                tty.until_visible("Model: lab/one").await;
            } else {
                tty.send("\x1b[27u").await;
            }
        }
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(peer.messages("session/new").len(), 1);
        assert_eq!(peer.messages("session/prompt").len(), 1);
    }
}

#[tokio::test]
async fn headless_streams_before_settlement_and_reopens_with_load() {
    let peer = Peer::new();
    let mut child = peer
        .cmd(&[
            "--session",
            "test.db",
            "--model",
            "lab/two:high",
            "--prompt",
            "stream",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        "first chunk"
    );
    fs::write(peer.0.home().join("continue"), "").unwrap();
    assert!(
        timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(
        lines.next_line().await.unwrap().unwrap(),
        "two:high finished"
    );
    assert!(lines.next_line().await.unwrap().is_none());
    success(run(&mut peer.cmd(&["use", "antigravity", "neon"])).await);
    let mut tty = Pty::open(&mut peer.cmd(&["--session", "test.db", "--fullscreen"]));
    tty.ready().await;
    tty.send("/session\r").await;
    tty.until_visible("Model: lab/two").await;
    tty.send("\x1b[27u").await;
    tty.send("resumed\r").await;
    tty.until_idle("two:low finished").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(
        peer.messages("session/load")[0]["sessionId"],
        "conversation"
    );
    assert_eq!(
        peer.messages("session/prompt")[1]["prompt"],
        json!([{"type":"text","text":"resumed"}])
    );
    let output = success(run(&mut peer.cmd(&["--prompt", "fresh", "--thinking", "high"])).await);
    assert_eq!(output.trim(), "neon:high finished");
    let denied =
        success(run(&mut peer.cmd(&["--model", "antigravity/neon", "--prompt", "review"])).await);
    assert_eq!(denied.trim(), "peer streaming denied");
}
