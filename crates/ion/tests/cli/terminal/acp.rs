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
async fn connected_cycle_uses_live_options_without_a_probe() {
    let peer = Peer::new();
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session", "--model", "lab/one"]));
    tty.ready().await;
    tty.send("live models\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("\x1b[Z").await;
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
    tty.until_model_row("neon", "antigravity").await;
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
    tty.until_visible("Model: antigravity/neon").await;
    tty.send("\x1b[Z").await;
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
    tty.until_visible("› Allow once").await;
    tty.send("\r").await;
    tty.until_idle("approved").await;
    tty.send("\x1b[Z").await;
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
    tty.until_visible("Model (2/4)").await;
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
    tty.until_model_row("one", "lab").await;
    tty.send("one\x13").await;
    tty.until_visible("Default model: lab/one").await;
    tty.send("first\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("/model lab/two:high\r").await;
    tty.until_visible("Model: lab/two").await;
    tty.send("second\r").await;
    tty.until_idle("two:high finished").await;
    for (i, key) in ["\x1b[27u", "\x03"].into_iter().enumerate() {
        tty.send("stall\r").await;
        tty.until_frame("stalled peer", |s| {
            s.contains("waiting for stop") && s.contains("Working")
        })
        .await;
        let draft = format!("preserved draft {i}");
        tty.send(&draft).await;
        tty.until_visible(&draft).await;
        tty.send(key).await;
        tty.until_frame("cancelled with draft", |s| {
            s.contains(&draft) && s.contains("Turn stopped")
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
    let mut tty = Pty::open(&mut peer.cmd(&["--fullscreen", "--no-session"]));
    tty.ready().await;
    tty.send("/resume\r").await;
    tty.until_visible("original question").await;
    tty.send("\r").await;
    tty.until_idle("one:low finished").await;
    tty.send("\x1b[Z").await;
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
    tty.until_visible("Model: lab/two").await;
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
