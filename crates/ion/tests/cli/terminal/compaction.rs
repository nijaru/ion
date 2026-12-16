use ion_harness::auth::AuthStore;
use ion_session::SqliteHistory;

use super::{
    auth::login_key,
    sessions::{request, say},
    *,
};

async fn settled(tty: &mut Pty, home: &IonHome, chat: &TcpListener) {
    tty.send("material to summarize\r").await;
    let (mut conn, _) = request(chat).await;
    say(&mut conn, "settled material").await;
    tty.until("settled material").await;
    timeout(WAIT, async {
        let mut poll = tokio::time::interval(Duration::from_millis(5));
        while fs::read_dir(home.sessions()).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path.extension().is_some_and(|ext| ext == "db")
                && SqliteHistory::open(path)
                    .unwrap()
                    .unfinished_turn()
                    .unwrap()
                    .is_some()
        }) {
            poll.tick().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn compaction_auth_is_guarded_disabled_reloaded_and_fresh_in_new_sessions() {
    let (Some(chat), Some(summary)) = (listen().await, listen().await) else {
        return;
    };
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
    let mut tty = Pty::open(&mut cli.cmd([
        "--read-only",
        "--compaction-model",
        "summary-local/summarizer",
    ]));
    tty.ready().await;
    settled(&mut tty, &home, &chat).await;
    tty.send("/compact\r").await;
    let (_conn, hdr, _) = crate::auth::request(&summary, "/v1/chat/completions").await;
    assert_eq!(hdr["authorization"], "Bearer old-key");
    tty.send("/logout summary-local\r").await;
    tty.until("Wait for the current turn to finish before signing out")
        .await;
    assert_eq!(
        store.api_key("summary-local").unwrap().as_deref(),
        Some("old-key")
    );
    tty.send("after summary\r").await;
    tty.until_visible("Follow-up: after summary").await;
    tty.send("\x1b[27u").await;
    tty.until_frame("restored compaction follow-up", |frame| {
        frame.contains("Compaction cancelled — queued prompt restored")
            && frame.contains("after summary")
            && !frame.contains("Follow-up: after summary")
    })
    .await;
    tty.send("\x03/logout summary-local\r").await;
    tty.until("Compaction model summary-local/summarizer unavailable")
        .await;
    assert!(store.api_key("summary-local").unwrap().is_none());
    tty.send("/compact\r").await;
    tty.until("Compaction model unavailable; run /login").await;
    tty.send("/new\r").await;
    tty.until("Compaction model summary-local/summarizer unavailable; run /login")
        .await;

    login_key(&mut tty, "summary-local").await;
    tty.until("Compaction model summary-local/summarizer reloaded")
        .await;
    for new in [false, true] {
        if new {
            tty.send("/new\r").await;
        }
        settled(&mut tty, &home, &chat).await;
        tty.send("/compact\r").await;
        let (mut conn, hdr, req) = crate::auth::request(&summary, "/v1/chat/completions").await;
        assert_eq!(hdr["authorization"], format!("Bearer {}", super::auth::KEY));
        assert_eq!(decode(&req)["model"], "summarizer");
        say(&mut conn, "compact result").await;
        tty.until_visible("Context compacted").await;
    }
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
            "Automatically compact near context limit"
        })
        .await;
        tty.send("\r\x1b[27u\x1b[27u/session\r").await;
        tty.until("Auto-compaction off").await;
        assert_eq!(home.load().unwrap().compaction.enabled, locked);
        tty.send("\x1b[27u/quit\r").await;
        tty.done().await;
    }
}
