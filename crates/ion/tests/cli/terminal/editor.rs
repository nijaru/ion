use super::sessions::{request, say};
use super::*;
use rustix::process::{Pid, Signal, kill_process, test_kill_process};

async fn raw_editor(cli: &Cli) -> (Pty, Pid) {
    save(cli, vec![route("first", "127.0.0.1:1")]);
    let editor = cli.path().join("raw.sh");
    fs::write(&editor, "#!/bin/sh\nset -e\nstty raw -echo\nsleep 60 &\necho $! > descendant\necho EDITOR_READY\nwait\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--read-only"])
            .env("VISUAL", editor),
    );
    tty.ready().await;
    tty.send("\x07").await;
    tty.until("EDITOR_READY").await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ECHO)
    );
    let pid = fs::read_to_string(cli.path().join("descendant")).unwrap();
    (tty, Pid::from_raw(pid.trim().parse().unwrap()).unwrap())
}

async fn gone(pid: Pid) {
    timeout(WAIT, async {
        while test_kill_process(pid) != Err(rustix::io::Errno::SRCH) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn super_arrows_edit_the_edges_of_the_middle_wrapped_row() {
    let cli = Cli::new();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::sized(&mut cli.cmd(["--no-session"]), None, 42, 20);
    tty.ready().await;
    // The margin and caret leave 40 columns. Inserting X pushes one b onto the last row.
    tty.send(&format!("{}{}tail", "a".repeat(40), "b".repeat(40)))
        .await;
    tty.until_visible("tail").await;
    tty.send("\x1b[A\x1b[1;9DX\x1b[1;9CY").await;
    tty.until_visible("Ybtail").await;
    assert!(
        tty.parser
            .screen()
            .contents()
            .contains(&format!("X{}", "b".repeat(39)))
    );
    tty.send("\x05\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn suspend_with_buffered_shell_input_keeps_only_the_original_draft() {
    let cli = Cli::new();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session"]));
    tty.ready().await;
    tty.send("original\x1ashell-marker\r").await;
    tty.until_visible("Early input discarded").await;
    let frame = tty.parser.screen().contents();
    assert!(frame.contains("original") && !frame.contains("shell-marker"));
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn enter_buffered_before_external_edit_cannot_submit_the_replacement() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let editor = cli.path().join("replace.sh");
    fs::write(
        &editor,
        "#!/bin/sh\ntouch edited\nprintf replacement > \"$1\"\n",
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut tty = Pty::open(cli.cmd(["--no-session"]).env("VISUAL", editor));
    tty.ready().await;
    tty.send("original\x07\r").await;
    tty.until_visible("Early input discarded").await;
    assert!(tty.parser.screen().contents().contains("original"));
    assert!(!cli.path().join("edited").exists());

    tty.send("\x07").await;
    tty.until_visible("replacement").await;
    assert!(
        !tty.parser
            .screen()
            .contents()
            .contains("Early input discarded")
    );
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    let msg = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(msg["content"], "replacement");
    say(&mut conn, "received").await;
    tty.until_idle("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn external_edit_keeps_a_folded_shell_example_literal() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("first", sock.local_addr().unwrap())]);
    let editor = cli.path().join("append.sh");
    fs::write(&editor, "#!/bin/sh\nprintf ' edited' >> \"$1\"\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut tty = Pty::open(cli.cmd(["--no-session"]).env("VISUAL", editor));
    tty.ready().await;
    let text = format!("!echo {}", "x".repeat(1001));
    tty.send(&format!("\x1b[200~{text}\x1b[201~")).await;
    tty.until_visible("[Paste").await;
    tty.send("\x07").await;
    tty.until_visible(" edited").await;
    assert!(tty.parser.screen().contents().contains("Literal text"));
    tty.send("\r").await;
    let (mut conn, req) = request(&sock).await;
    let msg = req["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(msg["content"], format!("{text} edited"));
    say(&mut conn, "received").await;
    tty.until_idle("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn signal_restores_editor_termios_and_stops_descendants() {
    let cli = Cli::new();
    let (mut tty, pid) = raw_editor(&cli).await;
    kill_process(
        Pid::from_raw(tty.child.id().unwrap() as i32).unwrap(),
        Signal::TERM,
    )
    .unwrap();
    let status = timeout(WAIT, tty.child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(143));
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
    gone(pid).await;
}

#[tokio::test]
async fn master_close_stops_editor_without_a_controlling_terminal() {
    let cli = Cli::new();
    let (mut tty, pid) = raw_editor(&cli).await;
    drop(tty.master);
    let status = timeout(WAIT, tty.child.wait()).await.unwrap().unwrap();
    assert!(status.success(), "{status}");
    gone(pid).await;
}
