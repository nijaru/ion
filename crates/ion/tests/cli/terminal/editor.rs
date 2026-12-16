use super::*;
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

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
    (tty, Pid::from_raw(pid.trim().parse().unwrap()))
}

async fn gone(pid: Pid) {
    timeout(WAIT, async {
        while kill(pid, None) != Err(nix::errno::Errno::ESRCH) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn signal_restores_editor_termios_and_stops_descendants() {
    let cli = Cli::new();
    let (mut tty, pid) = raw_editor(&cli).await;
    kill(
        Pid::from_raw(tty.child.id().unwrap() as i32),
        Signal::SIGTERM,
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
