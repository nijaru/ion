use ion_coding::auth::AuthStore;

use super::*;

const KEY: &str = "hidden-pty-fixture-key";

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
async fn tui_login_does_not_suspend_during_a_turn() {
    let Some(sock) = listen().await else { return };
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
    tty.until("Wait for the current turn").await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ICANON)
    );
    assert!(!home.path().join("auth.json").exists());
    tty.send("\x1b").await;
    tty.until("Stopped").await;
    tty.send("\x04").await;
    tty.done().await;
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
    tty.until("(1/1)").await;
    tty.until("\x1b[?2026l").await;
    tty.send("\r").await;
    tty.until("API key for anthropic (input hidden): ").await;
    let mode = tcgetattr(&tty.slave).unwrap().local_modes;
    assert!(mode.contains(LocalModes::ICANON) && !mode.contains(LocalModes::ECHO));
    tty.send(&format!("{KEY}\r")).await;
    tty.until_clean("\x1b[6n", Some(KEY)).await;
    tty.send("\x1b[1;1R").await;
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
    tty.until("Remove stored").await;
    tty.until("anthropic  API key · saved in auth.json").await;
    tty.until("\x1b[?2026l").await;
    tty.send("\r").await;
    tty.until("(environment variables are unchanged)").await;
    assert!(store.saved_api_keys().unwrap().is_empty());
    tty.send("/logout\r").await;
    tty.until("No stored").await;
    tty.send("\x04").await;
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
}
