use ion_harness::auth::AuthStore;

use super::{
    auth::login_key,
    sessions::{request, say, settle_before_compact},
    *,
};

#[tokio::test]
async fn compaction_auth_is_guarded_disabled_reloaded_and_fresh_in_new_sessions() {
    let (chat, summary) = (listen().await, listen().await);
    let cli = Cli::new();
    let mut r = route("summarizer", summary.local_addr().unwrap());
    r.provider = "summary-local".into();
    r.api_key_env = Some("ION_PTY_SUMMARY_KEY".into());
    let home = save(&cli, vec![route("chat", chat.local_addr().unwrap()), r]);
    let store = AuthStore::new(home.clone());
    store
        .save_api_key("summary-local", "old-key".into())
        .await
        .unwrap();
    let args = [
        "--read-only",
        "--compaction-model",
        "summary-local/summarizer",
    ];
    let mut tty = Pty::open(&mut cli.cmd(args));
    tty.ready().await;
    settle_before_compact(&mut tty, &chat, "material to summarize\r").await;
    tty.send("/compact\r").await;
    let (_conn, hdr, _) = crate::auth::request(&summary, "/v1/chat/completions").await;
    assert_eq!(hdr["authorization"], "Bearer old-key");
    tty.until_visible("Esc cancels").await;
    tty.send("/logout summary-local\r").await;
    tty.until("Wait for the current turn to finish before signing out")
        .await;
    assert_eq!(
        store.api_key("summary-local").unwrap().as_deref(),
        Some("old-key")
    );
    tty.send("after summary\r").await;
    tty.until_frame("queued preview", |frame| {
        frame
            .lines()
            .any(|line| line.trim() == "Follow-up: after summary")
    })
    .await;
    tty.send("\x03").await;
    tty.until_frame("restored compaction follow-up", |frame| {
        frame.contains("Compaction cancelled — queued prompt restored")
            && frame.contains("after summary")
            && !frame.contains("Follow-up: after summary")
    })
    .await;
    tty.send("\x03/logout summary-local\r").await;
    tty.until_visible("Compaction model summary-local/summarizer unavailable")
        .await;
    assert!(store.api_key("summary-local").unwrap().is_none());
    tty.send("/compact\r").await;
    tty.until_visible("Compaction model unavailable; run /login")
        .await;
    tty.send("/new\r").await;
    tty.until_visible("Compaction model summary-local/summarizer unavailable; run /login")
        .await;

    // The old summarizer is closed. Changing credentials no longer needs a restart.
    login_key(&mut tty, "summary-local").await;
    tty.until_visible("Compaction model summary-local/summarizer reloaded")
        .await;
    for new in [false, true] {
        if new {
            tty.send("/new\r").await;
        }
        settle_before_compact(&mut tty, &chat, "material to summarize\r").await;
        tty.send("/compact\r").await;
        let (mut conn, hdr, req) = crate::auth::request(&summary, "/v1/chat/completions").await;
        assert_eq!(hdr["authorization"], format!("Bearer {}", super::auth::KEY));
        assert_eq!(decode(&req)["model"], "summarizer");
        say(&mut conn, "compact result").await;
        tty.until_visible("Context compacted").await;
    }
    tty.send("/logout summary-local\r").await;
    tty.until_visible("Removed stored API key for summary-local")
        .await;
    assert!(store.api_key("summary-local").unwrap().is_none());
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn overflow_fallback_is_visible_after_reopen_and_preserves_the_retry() {
    use tokio::io::AsyncWriteExt;
    let chat = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("chat", chat.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--read-only"]));
    tty.ready().await;
    tty.send("remember the interface\r").await;
    let (mut conn, _) = request(&chat).await;
    say(
        &mut conn,
        &format!("{}seed finished", "detail ".repeat(500)),
    )
    .await;
    tty.until_idle("seed finished").await;
    tty.send("continue the task\r").await;
    let (mut conn, _) = request(&chat).await;
    let body = r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#;
    conn.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    drop(conn);
    tty.until_visible("Esc stops turn").await;
    let (mut summary, req) = request(&chat).await;
    assert!(req.to_string().contains("Summarize the settled transcript"));
    assert!(!req.to_string().contains("continue the task"));
    tty.send("keep existing names\r").await;
    tty.until_frame("queued preview", |frame| {
        frame
            .lines()
            .any(|line| line.trim() == "Steer: keep existing names")
    })
    .await;
    say(&mut summary, "").await;
    let (mut retry, req) = request(&chat).await;
    let messages = req["messages"].to_string();
    assert_eq!(messages.matches("continue the task").count(), 1);
    assert!(messages.contains("remember the interface"));
    assert!(!messages.contains("seed finished"));
    assert!(!messages.contains("keep existing names"));
    tty.until_visible("Compaction · local fallback").await;
    say(&mut retry, "recovered answer").await;
    let (mut next, req) = request(&chat).await;
    let messages = req["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "keep existing names");
    assert_eq!(req.to_string().matches("keep existing names").count(), 1);
    say(&mut next, "names preserved").await;
    tty.until_idle("names preserved").await;
    tty.send("/quit\r").await;
    tty.done().await;
    let mut tty = Pty::open(&mut cli.cmd(["--continue"]));
    tty.reply_cursor().await;
    tty.until_visible("Compaction · local fallback").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn enabling_compaction_uses_the_configured_summarizer_without_reload() {
    let (chat, summary) = (listen().await, listen().await);
    let cli = Cli::new();
    let mut r = route("summarizer", summary.local_addr().unwrap());
    r.provider = "summary-local".into();
    let home = save(&cli, vec![route("chat", chat.local_addr().unwrap()), r]);
    home.update_config::<_, ConfigError>(|cfg| {
        cfg.compaction.enabled = false;
        cfg.compaction.model = Some("summary-local/summarizer".into());
        Ok(())
    })
    .unwrap();
    let mut tty = Pty::open(&mut cli.cmd(["--read-only"]));
    tty.ready().await;
    tty.send("/settings\r").await;
    tty.until("Settings (").await;
    tty.send("Auto-compaction").await;
    tty.until_visible("Summarize older turns when context runs low")
        .await;
    tty.send("\r\x1b[27u\x1b[27u/session\r").await;
    tty.until("Auto-compaction on").await;
    tty.send("\x1b[27u").await;
    settle_before_compact(&mut tty, &chat, "material to summarize\r").await;
    tty.send("/compact\r").await;
    let (mut conn, req) = request(&summary).await;
    assert_eq!(req["model"], "summarizer");
    say(&mut conn, "summary").await;
    tty.until_visible("Context compacted").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn settings_change_live_auto_compaction_but_not_cli_overrides() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("first", "127.0.0.1:1")]);
    for locked in [true, false] {
        let mut cmd = cli.cmd(["--no-session", "--read-only"]);
        if locked {
            cmd.arg("--no-compaction");
        }
        let mut tty = Pty::open(&mut cmd);
        tty.ready().await;
        tty.send("/session\r").await;
        tty.until(if locked {
            "Auto-compaction off"
        } else {
            "Auto-compaction on"
        })
        .await;
        tty.send("\x1b[27u/settings\r").await;
        tty.until("Settings (").await;
        tty.send("Auto-compaction").await;
        tty.until_visible(if locked {
            "Auto-compaction disabled by --no-compaction"
        } else {
            "Summarize older turns when context runs low"
        })
        .await;
        tty.send("\r\x1b[27u\x1b[27u/session\r").await;
        tty.until("Auto-compaction off").await;
        assert_eq!(home.load().unwrap().compaction.enabled, locked);
        tty.send("\x1b[27u/quit\r").await;
        tty.done().await;
    }
}
