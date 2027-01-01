use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

const TOKEN: &str = "dummy-token-replace-me";
const OSC: &str = "\x1b]7577;";

async fn report(tty: &mut Pty) -> String {
    tty.until_clean(OSC, Some(TOKEN)).await;
    let bytes = tty.take_until("\x1b\\").await;
    let sequence = String::from_utf8(bytes).unwrap();
    assert!(sequence.len() + OSC.len() <= 2048 && !sequence.contains(TOKEN));
    let (body, mac) = sequence
        .strip_suffix("\x1b\\")
        .unwrap()
        .rsplit_once(":mac=")
        .unwrap();
    assert_eq!(
        mac,
        format!("{:x}", Sha256::digest(format!("{body}:{TOKEN}")))
    );
    let mut fields = body.splitn(3, ':');
    assert_eq!(
        fields.next().unwrap(),
        format!("pid={}", tty.child.id().unwrap())
    );
    let time: u64 = fields
        .next()
        .unwrap()
        .strip_prefix("time=")
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .abs_diff(time)
            < 60
    );
    fields.next().unwrap().to_owned()
}

async fn command(tty: &mut Pty, cwd: &Path) -> Vec<String> {
    let fields = report(tty).await;
    let (argv, dir) = fields
        .strip_prefix("argv=")
        .unwrap()
        .split_once(":cwd=")
        .unwrap();
    let decode = |s: &str| String::from_utf8(STANDARD.decode(s).unwrap()).unwrap();
    assert_eq!(Path::new(&decode(dir)), cwd);
    let argv: Vec<_> = argv.split(',').map(decode).collect();
    assert_eq!(
        Path::new(&argv[0]).canonicalize().unwrap(),
        Path::new(env!("CARGO_BIN_EXE_ion")).canonicalize().unwrap()
    );
    assert_eq!(argv[1], "--session");
    assert!(argv[2].starts_with("id:"));
    assert_eq!(argv[3], "--cwd");
    assert_eq!(Path::new(&argv[4]), cwd);
    argv
}

#[tokio::test]
async fn authenticated_commands_follow_the_attached_journal_and_clear_on_quit() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let cwd = cli.path().join("workspace ; café");
    fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let mut tty = Pty::open(
        cli.cmd(["--cwd", cwd.to_str().unwrap(), "--read-only", "--no-skills"])
            .env("OSC7577_TOKEN", TOKEN),
    );
    tty.reply_cursor().await;
    let first = command(&mut tty, &cwd).await;
    assert_eq!(first[5..], ["--no-skills", "--read-only"]);
    tty.send("/new\r").await;
    assert_eq!(report(&mut tty).await, "clear=1");
    let second = command(&mut tty, &cwd).await;
    assert_ne!(first[2], second[2]);
    for argv in [&first, &second] {
        let id = argv[2].strip_prefix("id:").unwrap();
        let db =
            ion_session::SqliteHistory::open(home.sessions().join(format!("{id}.db"))).unwrap();
        assert_eq!(db.header().unwrap().session.0, id);
    }
    tty.send("/name chosen\r").await;
    tty.until("Session name saved").await;
    tty.send("/quit\r").await;
    assert_eq!(report(&mut tty).await, "clear=1");
    tty.done().await;

    // The picker itself is a temporary memory session, not a resume target.
    let mut tty = Pty::open(
        cli.cmd(["-r", "--no-tools", "private startup prompt"])
            .current_dir(&cwd)
            .env("OSC7577_TOKEN", TOKEN),
    );
    tty.reply_cursor().await;
    let mut picker = tty.take_until("chosen").await;
    // A label can arrive before the picker has finished painting its selection.
    picker.extend(tty.take_until("\x1b[?2026l").await);
    assert!(!String::from_utf8_lossy(&picker).contains(OSC));
    tty.send("\r").await;
    let picked = command(&mut tty, &cwd).await;
    assert_eq!(picked[2], second[2]);
    assert_eq!(picked[5..], ["--no-tools"]);
    tty.send("\x15\x04").await;
    assert_eq!(report(&mut tty).await, "clear=1");
    tty.done().await;
}

#[tokio::test]
async fn terminal_shutdown_keeps_the_record_and_restarts_without_replaying_work() {
    use rustix::process::{Pid, Signal, kill_process};
    let cli = Cli::new();
    save(&cli, vec![route("test", "127.0.0.1:1")]);
    let mut args = vec!["--fullscreen".to_owned()];
    for (signal, code) in [(Signal::HUP, 129), (Signal::TERM, 143)] {
        let mut tty = Pty::open(cli.cmd(&args).env("OSC7577_TOKEN", TOKEN));
        tty.reply_cursor().await;
        let argv = command(&mut tty, &cli.path().canonicalize().unwrap()).await;
        if args.len() > 1 {
            assert_eq!(args, argv[1..]);
        }
        args = argv[1..].to_vec();
        kill_process(
            Pid::from_raw(tty.child.id().unwrap() as i32).unwrap(),
            signal,
        )
        .unwrap();
        assert_eq!(
            timeout(WAIT, tty.child.wait())
                .await
                .unwrap()
                .unwrap()
                .code(),
            Some(code)
        );
        let _ = tty.master.read_to_end(&mut tty.buf);
        assert!(!String::from_utf8_lossy(&tty.buf).contains(OSC));
    }
}

#[tokio::test]
async fn editor_cannot_claim_the_terminal_and_unverifiable_switch_retires_the_record() {
    let cli = Cli::new();
    let home = save(&cli, vec![route("test", "127.0.0.1:1")]);
    let editor = cli.path().join("editor");
    fs::write(
        &editor,
        "#!/bin/sh\ntest -z \"${OSC7577_TOKEN+x}\" && : > stripped\n",
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut tty = Pty::open(
        cli.cmd(["--read-only"])
            .env("VISUAL", editor)
            .env("OSC7577_TOKEN", TOKEN),
    );
    tty.reply_cursor().await;
    let cwd = cli.path().canonicalize().unwrap();
    let first = command(&mut tty, &cwd).await;
    tty.send("draft\x07").await;
    tty.reply_cursor().await;
    assert_eq!(command(&mut tty, &cwd).await, first);
    assert!(cli.path().join("stripped").is_file());

    // We cannot exclude a duplicate of the next session in this archive.
    fs::write(home.sessions().join("unknown.db"), b"unreadable").unwrap();
    tty.send("\x15/new\r").await;
    // This unnamed journal is not listed. Confirm losing the cut only
    // after the prompt is visible; registration still belongs to it.
    tty.until_visible("Discard cut text?").await;
    tty.send("\x1b[B\r").await;
    assert_eq!(report(&mut tty).await, "clear=1");
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn switch_retires_registration_before_buffered_editor_handoff() {
    let cli = Cli::new();
    save(&cli, vec![route("test", "127.0.0.1:1")]);
    let editor = cli.path().join("editor");
    fs::write(&editor, "#!/bin/sh\necho editor-started\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut tty = Pty::open(
        cli.cmd(["--read-only"])
            .env("VISUAL", editor)
            .env("OSC7577_TOKEN", TOKEN),
    );
    tty.reply_cursor().await;
    let cwd = cli.path().canonicalize().unwrap();
    let first = command(&mut tty, &cwd).await;
    tty.send("/new\r\x07").await;
    let handoff = tty.take_until("editor-started").await;
    assert!(String::from_utf8_lossy(&handoff).contains(":clear=1:mac="));
    tty.reply_cursor().await;
    assert_ne!(command(&mut tty, &cwd).await[2], first[2]);
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn skips_ephemeral_external_and_unsafe_launches() {
    let cli = Cli::new();
    save(&cli, vec![route("test", "127.0.0.1:1")]);
    for args in [
        vec!["--no-session"],
        vec!["--session", "outside.db"],
        vec!["--system-prompt", "private"],
    ] {
        let mut tty = Pty::open(cli.cmd(args).env("OSC7577_TOKEN", TOKEN));
        tty.reply_cursor().await;
        tty.until_clean("\x1b[?25h", Some(OSC)).await;
        // Registration is asynchronous. Exercise input after first paint too.
        tty.send("Z").await;
        tty.until_clean("Z", Some(OSC)).await;
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}
