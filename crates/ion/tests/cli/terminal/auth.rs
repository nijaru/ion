use ion_harness::auth::AuthStore;

use super::*;

pub(super) const KEY: &str = "hidden-pty-fixture-key";
const FRAME_END: &str = "\x1b[?2026l";
const OLD_KEY: &str = "old-pty-fixture-key";
const ENV_KEY: &str = "env-pty-fixture-key";
const KEY_ENV: &str = "ION_PTY_FIXTURE_API_KEY";

pub(super) async fn login_key(tty: &mut Pty, provider: &str) {
    tty.send(&format!("/login {provider}\r")).await;
    tty.until(&format!("API key for {provider} (input hidden): "))
        .await;
    tty.send(&format!("{KEY}\r")).await;
    tty.until_clean("\x1b[2G\x1b[6n\x1b8", Some(KEY)).await;
    tty.send("\x1b[1;1R\x1b[1;1R\x1b[1;2R").await;
}

async fn prompt_with_key(tty: &mut Pty, sock: &TcpListener, key: &str) {
    tty.send("hello\r").await;
    let (mut conn, hdr, req) = crate::auth::request(sock, "/v1/chat/completions").await;
    assert_eq!(hdr["authorization"], format!("Bearer {key}"));
    assert_eq!(decode(&req)["model"], "first");
    assert!(!decode(&req).to_string().contains("early-marker"));
    respond(
        &mut conn,
        &[
            json!({"choices":[{"index":0,"delta":{"content":"key accepted"}}]}),
            json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
        ],
    )
    .await;
    tty.until_clean("key accepted", Some(key)).await;
}

#[tokio::test]
async fn login_typeahead_never_becomes_a_prompt_or_a_message() {
    for (prefix, tail) in [
        ("early-marker\r", ""),
        ("\x1b", "[200~early-marker\x1b[201~\r"),
        ("\x1b[200~early-marker", "-tail\x1b[201~\r"),
    ] {
        let sock = listen().await;
        let cli = Cli::new();
        let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
        let store = AuthStore::new(home);
        store.save_api_key("local", OLD_KEY.into()).await.unwrap();
        let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
        tty.ready().await;
        tty.send(&format!("/login local\r{prefix}")).await;
        if !tail.is_empty() {
            tty.until_visible("Discarding early input").await;
            tty.send(tail).await;
        }
        tty.until_visible("Early input discarded").await;
        assert!(!tty.parser.screen().contents().contains("early-marker"));
        assert_eq!(store.api_key("local").unwrap().as_deref(), Some(OLD_KEY));
        login_key(&mut tty, "local").await;
        tty.until_visible("Saved API key for local").await;
        prompt_with_key(&mut tty, &sock, KEY).await;
        tty.send("/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn tui_login_rotates_the_key_on_the_next_turn() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let config = fs::read(home.path().join("config.json")).unwrap();
    let store = AuthStore::new(home);
    store.save_api_key("local", OLD_KEY.into()).await.unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    login_key(&mut tty, "local").await;
    tty.until_clean("Saved API key for local", Some(KEY)).await;
    assert_eq!(store.api_key("local").unwrap().as_deref(), Some(KEY));
    prompt_with_key(&mut tty, &sock, KEY).await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(fs::read(cli.home().join("config.json")).unwrap(), config);
}

#[tokio::test]
async fn switching_sessions_releases_the_previous_credential_binding() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let store = AuthStore::new(home);
    store.save_api_key("local", OLD_KEY.into()).await.unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("/new\r/logout local\r").await;
    tty.until_visible("Removed stored API key for local").await;
    assert!(store.api_key("local").unwrap().is_none());
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn tui_logout_disables_the_live_route_without_credentials() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let config = fs::read(home.path().join("config.json")).unwrap();
    let store = AuthStore::new(home);
    store.save_api_key("local", OLD_KEY.into()).await.unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--read-only"]));
    tty.ready().await;
    tty.send("/logout local\r").await;
    tty.until("Removed stored API key for local").await;
    tty.until("no model").await;
    assert!(store.api_key("local").unwrap().is_none());
    tty.send("hello\r").await;
    tty.until_visible("run /providers").await;
    assert!(tty.parser.screen().contents().contains("hello"));
    let path = fs::read_dir(cli.home().join("sessions"))
        .unwrap()
        .map(|r| r.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "db"))
        .unwrap();
    assert_eq!(
        ion_session::SqliteHistory::open(path)
            .unwrap()
            .rev()
            .unwrap(),
        ion_session::Seq(0)
    );
    tty.send("\x03\x04").await;
    tty.done().await;
    assert_eq!(
        sock.into_std().unwrap().accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(cli.home().join("config.json")).unwrap(), config);
}

#[tokio::test]
async fn logout_disables_the_route_even_if_config_broke_after_launch() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let path = home.path().join("config.json");
    let config = fs::read(&path).unwrap();
    let store = AuthStore::new(home);
    store.save_api_key("local", OLD_KEY.into()).await.unwrap();
    let mut tty = Pty::open(&mut cli.cmd([
        "--no-session",
        "--read-only",
        "--compaction-model",
        "local/first",
    ]));
    tty.ready().await;
    fs::write(&path, "{").unwrap();
    tty.send("/logout local\r").await;
    tty.until("Cannot load config.json").await;
    tty.until("Removed stored API key for local").await;
    assert!(store.api_key("local").unwrap().is_none());
    tty.send("hello\r").await;
    tty.until_visible("run /providers").await;
    fs::write(path, config).unwrap();
    tty.send("\x03").await;
    login_key(&mut tty, "local").await;
    tty.until("reloaded").await;
    prompt_with_key(&mut tty, &sock, KEY).await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn tui_auth_reports_env_precedence_and_logout_keeps_the_env_key() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut r = route("first", sock.local_addr().unwrap());
    r.api_key_env = Some(KEY_ENV.into());
    let home = save(&cli, vec![r]);
    let store = AuthStore::new(home);
    store.save_api_key("local", OLD_KEY.into()).await.unwrap();
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--read-only"])
            .env(KEY_ENV, ENV_KEY),
    );
    tty.ready().await;
    login_key(&mut tty, "local").await;
    tty.until_clean(&format!("{KEY_ENV} overrides the saved key"), Some(KEY))
        .await;
    assert_eq!(store.api_key("local").unwrap().as_deref(), Some(KEY));
    tty.send("/logout local\r").await;
    tty.until(&format!("Still using {KEY_ENV}")).await;
    assert!(store.api_key("local").unwrap().is_none());
    prompt_with_key(&mut tty, &sock, ENV_KEY).await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn tui_login_refuses_plain_http_lan_without_prompting_for_a_key() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "192.168.1.2")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("/login local\r").await;
    tty.reply_cursor().await;
    let text = tty
        .take_until("API key login requires HTTPS for non-loopback routes")
        .await;
    assert!(!String::from_utf8_lossy(&text).contains("API key for local"));
    assert!(!home.path().join("auth.json").exists());
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn first_custom_provider_offers_the_next_step_without_selecting_or_sending() {
    for needs_key in [false, true] {
        let cli = Cli::new();
        let home = IonHome::new(cli.home());
        let sock = listen().await;
        let mut tty = Pty::open(&mut cli.cmd(["--read-only", "review this"]));
        tty.reply_cursor().await;
        tty.until_visible("+ Add custom provider").await;
        tty.send("add custom\r").await;
        tty.until("Provider name: ").await;
        let env = if needs_key { "ION_MISSING_LAB_KEY" } else { "" };
        tty.send(&format!(
            "lab\rhttp://{}/v1\rchat\r{env}\rbeacon\r64000\r",
            sock.local_addr().unwrap()
        ))
        .await;
        tty.until("Save provider lab?").await;
        tty.send("y\r").await;
        tty.reply_cursor().await;
        tty.until_visible(if needs_key {
            "› Save API key"
        } else {
            "› Choose a model"
        })
        .await;
        assert!(home.load().unwrap().active().is_none());
        assert!(
            timeout(Duration::from_millis(100), sock.accept())
                .await
                .is_err()
        );
        if needs_key {
            tty.send("\x1b[27u").await;
            tty.until_visible("›   lab").await;
            tty.send("\x1b[27u").await;
            tty.until_visible("review this").await;
        } else {
            tty.send("\r").await;
            drop(model_list_request(&sock, false).await);
            tty.until_model_row("beacon", "lab").await;
            tty.send("\r").await;
            tty.until_frame("held draft on selected model", |s| {
                s.contains("Model: lab/beacon") && s.contains("review this")
            })
            .await;
            assert_eq!(active(&home).model, "beacon");
            tty.confirm_draft().await;
            let (mut conn, req) = super::sessions::request(&sock).await;
            assert_eq!(req["model"], "beacon");
            assert_eq!(
                req["messages"].as_array().unwrap().last().unwrap()["content"],
                "review this"
            );
            assert_read_only_tools(&req);
            super::sessions::say(&mut conn, "checked").await;
            tty.until_idle("checked").await;
        }
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn providers_add_a_route_then_switch_without_changing_the_draft_or_default() {
    let cli = Cli::new();
    let sock = listen().await;
    let first = route("first", "127.0.0.1:1");
    let home = save(&cli, vec![first.clone()]);
    let db = home.sessions().join("switch.db");
    let args = ["--session", db.to_str().unwrap(), "--read-only"];
    let open = || Pty::open(cli.cmd(args).env("ION_TEST_LIST_KEY", "fixture-key"));
    let mut tty = open();
    tty.ready().await;
    tty.send("pending draft\x0c").await;
    tty.until_model_row("first", "local").await;
    tty.send("\x0c").await;
    tty.until_visible("+ Add custom provider").await;
    tty.send("add custom\r").await;
    tty.until("Provider name: ").await;
    tty.send(&format!(
        "lab\rhttp://{}/v1\rchat\rION_TEST_LIST_KEY\rsecond\r64000\r",
        sock.local_addr().unwrap()
    ))
    .await;
    tty.until("Save provider lab?").await;
    tty.send("y\r").await;
    tty.reply_cursor().await;
    tty.until_visible("›   lab").await;
    tty.send("\r").await;
    tty.until_visible("Browse and refresh models").await;
    tty.send("\r").await;
    // Discovery may fail; the explicitly configured model must still work.
    drop(models_request(&sock).await);
    tty.until_frame("only lab is shown", |s| {
        s.contains("64k context")
            && model_row(s, "second", "lab")
            && !model_row(s, "first", "local")
    })
    .await;
    tty.send("\r").await;
    tty.until_frame("draft on new provider", |s| {
        s.contains("Model: lab/second") && s.contains("pending draft")
    })
    .await;
    let submit = async |tty: &mut Pty, prompt: &str, reply: &str| {
        tty.confirm_draft().await;
        let (mut conn, hdr, body) = crate::auth::request(&sock, "/v1/chat/completions").await;
        assert_eq!(hdr["authorization"], "Bearer fixture-key");
        let req = decode(&body);
        assert_eq!(req["model"], "second");
        let messages = req["messages"].as_array().unwrap();
        assert_eq!(messages.last().unwrap()["content"], prompt);
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["role"] == "user" && m["content"] == "pending draft")
                .count(),
            1
        );
        assert_read_only_tools(&req);
        super::sessions::say(&mut conn, reply).await;
        tty.until_idle(reply).await;
        tty.send("/quit\r").await;
        tty.done().await;
        assert_eq!(active(&home), first);
    };
    submit(&mut tty, "pending draft", "first review").await;

    let mut reopened = open();
    reopened.ready().await;
    reopened.send("continue review").await;
    submit(&mut reopened, "continue review", "second review").await;
}

#[tokio::test]
async fn model_picker_returns_from_providers_and_list_edits_with_its_filter_and_draft() {
    let cli = Cli::new();
    let mut lab = route("other", "127.0.0.1:1");
    lab.provider = "lab".into();
    let home = save(
        &cli,
        vec![
            route("alpha", "127.0.0.1:1"),
            route("beta", "127.0.0.1:1"),
            lab,
        ],
    );
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("draft\x0cbeta").await;
    tty.until_model_row("beta", "local").await;
    tty.send("\x0clab\r").await;
    tty.until_visible("Browse and refresh models").await;
    tty.send("\r").await;
    tty.until_model_row("other", "lab").await;
    tty.send("\tlocal\r").await;
    tty.until_frame("switched provider without a stale lab/ query", |frame| {
        model_row(frame, "alpha", "local")
            && model_row(frame, "beta", "local")
            && !model_row(frame, "other", "lab")
    })
    .await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Browse and refresh models").await;
    tty.send("\r").await;
    tty.until_model_row("other", "lab").await;
    tty.send("\x0c").await;
    tty.until_visible("Providers (1/1)").await;
    tty.send("\x03").await;
    tty.until_frame("restored filter", |frame| {
        frame.lines().any(|line| line.trim() == "beta")
    })
    .await;
    tty.send("\x05").await;
    tty.until_visible("› ✓ 3. beta").await;
    tty.send("\r\x1b[27u").await;
    tty.until_model_row("beta", "local").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Search models…").await;
    tty.send("\x1b[27u").await;
    tty.until_visible(" draft").await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
    let cfg = home.load().unwrap();
    assert!(cfg.enabled_models.is_empty());
    assert_eq!(cfg.active().unwrap().model, "alpha");
}

#[tokio::test]
async fn first_run_provider_sign_in_saves_the_default() {
    let cli = Cli::new();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.reply_cursor().await;
    tty.until_visible("Providers (").await;
    tty.send("deepseek\r").await;
    tty.until_visible("› Save API key").await;
    tty.send("\r").await;
    tty.until("API key for deepseek (input hidden): ").await;
    tty.send(&format!("{KEY}\r")).await;
    tty.reply_cursor().await;
    tty.until_visible("selected deepseek/deepseek-flash").await;
    assert_eq!(active(&IonHome::new(cli.home())).provider, "deepseek");
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn provider_picker_handles_missing_keys_and_removes_an_unrouted_key() {
    let cli = Cli::new();
    let mut routes = vec![route("first", "127.0.0.1:1")];
    for name in ["A", "B"] {
        let mut r = route(name, "127.0.0.1:1");
        r.provider = "lab".into();
        r.api_key_env = Some(format!("ION_TEST_UNSET_{name}"));
        routes.push(r);
    }
    let store = AuthStore::new(save(&cli, routes));
    store.save_api_key("retired", OLD_KEY.into()).await.unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("/providers\r").await;
    tty.until_visible("Providers (").await;
    tty.send("lab\r").await;
    tty.until_visible("› Save API key").await;
    tty.send("\x1b[27u").await;
    tty.until_visible("Providers (1/1)").await;
    tty.send("\x15retired\r").await;
    tty.until_visible("› Remove saved API key").await;
    tty.send("\r").await;
    tty.until_visible("Removed stored API key for retired")
        .await;
    assert!(store.api_key("retired").unwrap().is_none());
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn first_run_opens_providers_and_direct_login_selects_the_default() {
    let cli = Cli::new();
    let mut tty = Pty::open(&mut cli.cmd(["--read-only"]));
    tty.reply_cursor().await;
    tty.until("Providers").await;
    tty.until(FRAME_END).await;
    tty.send("\x1b").await;
    tty.until("no model").await;
    tty.send("/thinking\r").await;
    tty.until("Select a model with /model before changing thinking")
        .await;
    tty.send("/model\r").await;
    tty.until_visible("No models configured").await;
    tty.send("\x1b").await;
    tty.until("no model").await;
    tty.send("hello\r").await;
    tty.until("No model configured; run /providers").await;
    assert!(!cli.home().join("config.json").exists());

    tty.send("\x15/login\r").await;
    tty.until("Sign in to a provider").await;
    tty.until(FRAME_END).await;
    tty.send("anthropic").await;
    tty.until_visible("Sign in to a provider (1/1)").await;
    tty.send("\r").await;
    tty.until("API key for anthropic (input hidden): ").await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ECHO)
    );
    tty.send(&format!("{KEY}\r")).await;
    tty.until_clean("\x1b[2G\x1b[6n\x1b8", Some(KEY)).await;
    tty.send("\x1b[1;1R\x1b[1;1R\x1b[1;2R").await;
    tty.until_clean(
        "Saved API key for anthropic · selected anthropic/claude-opus-4-8",
        Some(KEY),
    )
    .await;
    tty.until("1.0M").await;
    let home = IonHome::new(cli.home());
    let cfg = home.load().unwrap();
    let active = cfg.active().unwrap();
    assert_eq!(active.provider, "anthropic");
    assert_eq!(active.model, "claude-opus-4-8");
    assert_eq!(active.effective_context_window(), Some(1_000_000));
    assert!(
        home.sessions().read_dir().unwrap().any(|e| e
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "db"))
    );
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn first_run_uses_environment_credentials_and_only_lists_ready_catalogs() {
    let cli = Cli::new();
    let out = run(cli.cmd(["-p", "hello"]).env("ANTHROPIC_API_KEY", KEY)).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no active model"));
    assert!(!cli.home().join("sessions").exists());
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--read-only"])
            .env("ANTHROPIC_API_KEY", KEY),
    );
    tty.reply_cursor().await;
    let initial = tty
        .take_until("Using anthropic/claude-opus-4-8 (use /model to switch)")
        .await;
    assert!(!String::from_utf8_lossy(&initial).contains("Sign in to a provider"));
    tty.until(FRAME_END).await;
    tty.send("/model\r").await;
    tty.until_visible("› ✓  claude-opus-4-8").await;
    let rows = tty.parser.screen().contents();
    for name in ["opus-4-8", "sonnet-4-6", "haiku-4-5"] {
        assert!(
            model_row(&rows, &format!("claude-{name}"), "anthropic"),
            "{rows:?}"
        );
    }
    for provider in ["openai", "openai-codex", "google", "no model"] {
        assert!(!rows.contains(provider), "{rows:?}");
    }
    tty.send("\x1b").await;
    // The selected model's detail row also contains the context window.
    tty.until_frame("back at the composer", |frame| {
        frame.contains("1.0M") && !frame.contains("Search models")
    })
    .await;
    tty.send("\x04").await;
    tty.done().await;
    assert!(!cli.home().join("config.json").exists());
}

#[tokio::test]
async fn first_run_never_retries_a_saved_default_with_catalog_credentials() {
    let cli = Cli::new();
    let mut saved = ion_harness::config::Provider::find("anthropic")
        .unwrap()
        .route(ion_harness::config::default_model("anthropic").unwrap());
    saved.api_key_env = Some(KEY_ENV.into());
    IonHome::new(cli.home())
        .update_config::<_, ConfigError>(|cfg| {
            cfg.update_route(saved);
            Ok(())
        })
        .unwrap();
    let mut tty = Pty::open(
        cli.cmd(["--no-session"])
            .env_remove(KEY_ENV)
            .env("ANTHROPIC_API_KEY", KEY),
    );
    tty.reply_cursor().await;
    tty.until("Providers").await;
    tty.until(FRAME_END).await;
    tty.send("\x1b[27u\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn explicit_model_login_preserves_the_literal_draft_and_global_default() {
    let sock = listen().await;
    let cli = Cli::new();
    let first = route("first", "127.0.0.1:1");
    let mut second = route("second", sock.local_addr().unwrap());
    second.provider = "fixture".into();
    second.api_key_env = Some(KEY_ENV.into());
    let home = save(&cli, vec![first.clone(), second]);
    let out = run(cli
        .cmd(["--model", "fixture/second", "-p", "hello"])
        .env_remove(KEY_ENV))
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing credential"));
    let mut tty = Pty::open(
        cli.cmd([
            "--model",
            "fixture/second",
            "--no-session",
            "--read-only",
            "/help",
        ])
        .env_remove(KEY_ENV),
    );
    tty.reply_cursor().await;
    tty.until("Active model fixture/second unavailable").await;
    tty.until(FRAME_END).await;
    tty.send("\x0c").await;
    tty.until_model_row("second", "fixture").await;
    tty.send("\x0c").await;
    tty.until_visible("Providers").await;
    tty.send("\r").await;
    tty.until("Save API key").await;
    tty.until(FRAME_END).await;
    tty.send("\r").await;
    tty.until("API key for fixture (input hidden): ").await;
    tty.send(&format!("{KEY}\r")).await;
    tty.until_clean("\x1b[2G\x1b[6n\x1b8", Some(KEY)).await;
    tty.send("\x1b[1;1R\x1b[1;1R\x1b[1;2R").await;
    tty.until_clean("Active model fixture/second reloaded", Some(KEY))
        .await;
    tty.until(FRAME_END).await;
    assert_eq!(active(&home), first);
    let sock = sock.into_std().unwrap();
    assert_eq!(sock.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let sock = TcpListener::from_std(sock).unwrap();
    tty.confirm_draft().await;
    let (mut conn, headers, body) = crate::auth::request(&sock, "/v1/chat/completions").await;
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    let req = decode(&body);
    assert_eq!(req["model"], "second");
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "/help"
    );
    super::sessions::say(&mut conn, "literal confirmed").await;
    tty.until("literal confirmed").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn login_reactivates_the_exact_unavailable_saved_route() {
    let cli = Cli::new();
    let route = ion_harness::config::Provider::find("openai")
        .unwrap()
        .route("gpt-5-mini");
    let home = save(&cli, vec![route]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.reply_cursor().await;
    tty.until("Active model openai/gpt-5-mini unavailable")
        .await;
    login_key(&mut tty, "openai").await;
    tty.until("Active model openai/gpt-5-mini reloaded").await;
    assert_eq!(active(&home).model, "gpt-5-mini");
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn unavailable_active_route_holds_the_initial_prompt_without_falling_back() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(
        &cli,
        vec![
            ion_harness::config::Provider::find("openai-codex")
                .unwrap()
                .route("gpt-6.2-sol"),
            route("ready", sock.local_addr().unwrap()),
        ],
    );
    let path = home.path().join("config.json");
    let before = fs::read(&path).unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only", "private draft"]));
    tty.reply_cursor().await;
    let frame = tty
        .take_until("Active model openai-codex/gpt-6.2-sol unavailable; run /login or /model")
        .await;
    if !String::from_utf8_lossy(&frame).contains("private draft") {
        tty.until("private draft").await;
    }
    tty.until("no model").await;
    tty.send("\x03\x04").await;
    tty.done().await;
    assert_eq!(
        sock.into_std().unwrap().accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn first_run_holds_the_initial_prompt_until_confirmation() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = IonHome::new(cli.home());
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.update_route(route("ready", sock.local_addr().unwrap()));
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only", "/help"]));
    tty.reply_cursor().await;
    let frame = tty
        .take_until("Using local/ready (use /model to switch)")
        .await;
    if !String::from_utf8_lossy(&frame).contains("/help") {
        tty.until("/help").await;
    }
    let sock = sock.into_std().unwrap();
    assert_eq!(sock.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let sock = TcpListener::from_std(sock).unwrap();
    tty.send("\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "/help"
    );
    tty.send("/quit\r").await;
    tty.done().await;
    assert!(home.load().unwrap().active().is_none());
}

#[tokio::test]
async fn auth_selectors_pick_providers_hide_keys_and_restore_the_terminal() {
    let cli = Cli::new();
    let home = save(
        &cli,
        vec![
            route("first", "127.0.0.1:1"),
            route("second", "127.0.0.1:1"),
        ],
    );
    let store = AuthStore::new(home);
    for cancel in ["\x1b", "q", "\x03"] {
        let mut tty = Pty::open(&mut cli.cmd(["login"]));
        tty.until("Sign in to a provider:").await;
        tty.send(cancel).await;
        tty.done().await;
        assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
        assert!(store.saved_api_keys().unwrap().is_empty());
    }
    let mut tty = Pty::open(&mut cli.cmd(["login"]));
    tty.until("Sign in to a provider:").await;
    for label in [
        "openai-codex  subscription",
        "openai  API key",
        "anthropic  API key",
        "google  API key",
        "local  API key",
    ] {
        tty.until(label).await;
    }
    tty.send("\x1b[B\x1b[B\r").await;
    tty.until("API key for anthropic (input hidden): ").await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ECHO)
    );
    tty.send(&format!("{KEY}\r")).await;
    tty.until_clean("Saved API key for anthropic", Some(KEY))
        .await;
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
    assert_eq!(store.saved_api_keys().unwrap(), ["anthropic"]);

    let mut tty = Pty::open(&mut cli.cmd(["logout"]));
    tty.until("Remove stored credentials:").await;
    tty.until("anthropic  API key · saved in auth.json").await;
    tty.send("1\r").await;
    tty.until("Removed stored API key for anthropic").await;
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
    assert!(store.saved_api_keys().unwrap().is_empty());
}

#[tokio::test]
async fn provider_setup_does_not_suspend_during_a_turn() {
    let sock = listen().await;
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("start\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    assert_eq!(read_request(&mut conn).await["model"], "first");
    tty.send("/login\r").await;
    tty.until("Sign in to a provider").await;
    tty.until("google").await;
    tty.until("\x1b[?2026l").await;
    tty.send("\r").await;
    tty.until_visible("Wait for the current turn to finish before signing in")
        .await;
    tty.send("/providers\r").await;
    tty.until_visible("Providers (").await;
    tty.send("add custom\r").await;
    tty.until_visible("Wait for the current turn to finish before adding a provider")
        .await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ICANON)
    );
    assert!(!home.path().join("auth.json").exists());
    tty.send("\x1b").await;
    tty.until("Turn stopped").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn hidden_key_entry_is_not_limited_by_canonical_tty_lines() {
    let cli = Cli::new();
    let mut tty = Pty::open(&mut cli.cmd(["login", "anthropic"]));
    let key = "long-fixture-key".repeat(140);
    tty.until("API key for anthropic (input hidden): ").await;
    tty.send(&format!("{key}\r")).await;
    tty.until_clean("Saved API key for anthropic", Some("long-fixture-key"))
        .await;
    tty.done().await;
    let store = AuthStore::new(IonHome::new(cli.home()));
    assert!(
        store
            .api_key("anthropic")
            .unwrap()
            .is_some_and(|s| s == key)
    );
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
}

#[tokio::test]
async fn sigquit_restores_hidden_login_terminal_without_saving() {
    use rustix::process::{Pid, Signal, kill_process};

    let cli = Cli::new();
    let mut tty = Pty::open(&mut cli.cmd(["login", "anthropic"]));
    tty.until("API key for anthropic (input hidden): ").await;
    tty.send("unsent-key").await;
    kill_process(
        Pid::from_raw(tty.child.id().unwrap().try_into().unwrap()).unwrap(),
        Signal::QUIT,
    )
    .unwrap();
    let status = timeout(WAIT, tty.child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(131));
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
    assert!(!cli.home().join("auth.json").exists());
}

#[tokio::test]
async fn browser_callback_keeps_terminal_hidden_through_token_exchange() {
    use url::Url;

    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(
        cli.cmd(["login", "openai-codex", "--no-browser"])
            .env(
                "ION_OAUTH_ISSUER",
                format!("http://{}", sock.local_addr().unwrap()),
            )
            .env("ION_OAUTH_CALLBACK_PORT", "0"),
    );
    let text = tty
        .take_until("Callback URL (input hidden; Ctrl-C to cancel): ")
        .await;
    let text = String::from_utf8(text).unwrap();
    let authorize = Url::parse(text.lines().find(|s| s.starts_with("http://")).unwrap()).unwrap();
    let q: std::collections::HashMap<_, _> = authorize.query_pairs().collect();
    let callback = Url::parse(&q["redirect_uri"]).unwrap();
    let mut rx = tokio::net::TcpStream::connect(("127.0.0.1", callback.port().unwrap()))
        .await
        .unwrap();
    tty.send("UNSUBMITTED_CALLBACK").await;
    rx.write_all(
        format!(
            "GET /auth/callback?code=fixture-code&state={} HTTP/1.1\r\nHost: localhost:{}\r\n\r\n",
            q["state"],
            callback.port().unwrap()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let (conn, _, _) = crate::auth::request(&sock, "/oauth/token").await;
    let flags = tcgetattr(&tty.slave).unwrap().local_modes;
    assert!(!flags.intersects(LocalModes::ECHO | LocalModes::ICANON));
    tty.send("LATE_CALLBACK\r").await;
    crate::auth::respond(
        conn,
        "200 OK",
        "application/json",
        &json!({
            "access_token": crate::auth::FIRST, "refresh_token": "fixture-refresh"
        })
        .to_string(),
    )
    .await;
    let bytes = tty.take_until("Signed in to openai-codex").await;
    let display = String::from_utf8(bytes).unwrap();
    assert!(!display.contains("UNSUBMITTED_CALLBACK") && !display.contains("LATE_CALLBACK"));
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
    fcntl_setfl(
        &tty.slave,
        fcntl_getfl(&tty.slave).unwrap() | OFlags::NONBLOCK,
    )
    .unwrap();
    assert_eq!(
        (&tty.slave).read(&mut [0; 256]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn tui_login_suspends_and_resumes_then_logout_removes_the_key() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    let store = AuthStore::new(home);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("/login\r").await;
    tty.until("Sign in to a provider").await;
    tty.until("google").await;
    tty.until("\x1b[?2026l").await;
    tty.send("anthropic").await;
    tty.until_visible("Sign in to a provider (1/1)").await;
    tty.send("\r").await;
    tty.until("API key for anthropic (input hidden): ").await;
    let mode = tcgetattr(&tty.slave).unwrap().local_modes;
    assert!(!mode.intersects(LocalModes::ICANON | LocalModes::ECHO));
    tty.send(&format!("{KEY}\r")).await;
    tty.until_clean("\x1b[2G\x1b[6n\x1b8", Some(KEY)).await;
    tty.send("\x1b[1;1R\x1b[1;1R\x1b[1;2R").await;
    tty.until_clean("Saved API key for anthropic", Some(KEY))
        .await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ICANON)
    );
    assert_eq!(store.saved_api_keys().unwrap(), ["anthropic"]);
    tty.send("/logout\r").await;
    tty.until_visible("anthropic  API key · saved in auth.json")
        .await;
    tty.send("\r").await;
    tty.until("(environment variables are unchanged)").await;
    assert!(store.saved_api_keys().unwrap().is_empty());
    tty.send("/logout\r").await;
    tty.until("No stored").await;
    tty.send("\x04").await;
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
}
