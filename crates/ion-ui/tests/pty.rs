#![cfg(any(target_os = "macos", target_os = "linux"))]
#![allow(clippy::unwrap_used)]

#[path = "../../../tests/support/pty.rs"]
mod pty;

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    panic::{self, AssertUnwindSafe},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use ion_agent::{Runtime, ScriptedProvider};
use ion_ai::{ContentPart, ModelId, ModelRef, ProviderId, Response, StopReason};
use ion_ui::{Mode, run_terminal_with_mode};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode as Perms, OFlags, fcntl_getfl, fcntl_setfl, open},
    termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize, ttyname},
};
use tokio::signal::unix::{SignalKind, signal};

const MODE_ON: &str = "\x1b[?1049h\x1b[>7u\x1b[?1006h\x1b[?1002h";
const MODE_OFF: &str = "\x1b[?1002l\x1b[?1006l\x1b[<u\x1b[?1049l\x1b[<u\x1b[?2004l";
const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn fixture() {
    let Ok(case) = std::env::var("ION_TUI_NATIVE_FIXTURE") else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    if case == "panic" {
        let saved = tcgetattr(io::stdin()).unwrap().local_modes;
        panic::set_hook(Box::new(move |_| {
            assert_eq!(tcgetattr(io::stdin()).unwrap().local_modes, saved);
            eprintln!("PREVIOUS_HOOK");
            println!("PANIC_PRINT");
        }));
        assert!(panic::catch_unwind(AssertUnwindSafe(|| rt.block_on(run(&case)))).is_err());
        assert!(panic::catch_unwind(|| panic!("after terminal drop")).is_err());
    } else {
        rt.block_on(run(&case));
    }
    eprintln!("FIXTURE_OK");
}

struct Stalled;

impl ion_agent::ModelProvider for Stalled {
    fn stream(&self, _: Arc<ion_ai::Request>) -> ion_agent::StreamFuture<'_> {
        use futures_util::{StreamExt, stream};
        let head = ion_ai::StreamEvent::TextDelta("LIVE_HEAD".into());
        let events: ion_agent::EventStream =
            Box::pin(stream::iter([Ok(head)]).chain(stream::pending()));
        Box::pin(async move { Ok(events) })
    }
}

async fn run(case: &str) {
    let reply = if case == "markdown" {
        "# PLAN_HEAD\n\n~~OLD_STEP~~\n\n- [ ] VERIFY_CHECK\n- [x] CHECK_DONE"
    } else {
        "REPLIED"
    };
    let provider = Arc::new(ScriptedProvider::new([Response {
        parts: vec![ContentPart::Text(reply.into())],
        stop: StopReason::EndTurn,
        response_id: None,
        usage: None,
    }]));
    let model = ModelRef {
        provider: ProviderId("test".into()),
        model: ModelId("test".into()),
    };
    let rt = if case == "stop-full" {
        Runtime::builder(Stalled, model)
    } else {
        Runtime::builder(provider.clone(), model)
    }
    .build()
    .unwrap();
    let session = rt.open_memory().await.unwrap();
    let mut trigger = signal(SignalKind::user_defined1()).unwrap();
    let mode = if matches!(
        case,
        "panic" | "full" | "palette-full" | "palette-prompt-full"
    ) {
        Mode::Fullscreen
    } else {
        Mode::Inline
    };
    tokio::select! {
        result = run_terminal_with_mode(&session, mode) => match (case, result) {
            ("full", Err(ion_ui::TuiError::Signal(143))) => {}
            (_, res) => res.unwrap(),
        },
        _ = async {
            trigger.recv().await;
            if case == "panic" {
                panic!("while raw");
            }
            let path = ttyname(io::stdin(), Vec::new()).unwrap();
            let mut fd = File::from(open(path, OFlags::WRONLY | OFlags::NONBLOCK | OFlags::NOCTTY, Perms::empty()).unwrap());
            for buf in [&[b'x'; 4096][..], b"x"] {
                loop {
                    match fd.write(buf) {
                        Ok(n) => assert!(n != 0),
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) => panic!("{err}"),
                    }
                }
            }
            eprintln!("OUTPUT_FULL");
            if case == "stop-full" {
                let turn = session.status().await.unwrap().1.unwrap();
                let summary = session.wait(turn).await.unwrap();
                assert_eq!(summary.outcome, ion_session::TurnOutcome::Stopped);
                eprintln!("TURN_STOPPED");
            }
            std::future::pending::<()>().await;
        } => {}
    }
    session.close().await.unwrap();
    let requests = provider.requests();
    if case.starts_with("palette-prompt") {
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].messages.last().unwrap().parts,
            [ContentPart::Text("PROMPT_TEST".into())]
        );
    } else if matches!(case, "paste" | "markdown") {
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].messages.last().unwrap().parts,
            [ContentPart::Text(
                if case == "paste" {
                    "draft\nlast"
                } else {
                    "show plan"
                }
                .into()
            )]
        );
    } else {
        assert!(requests.is_empty());
    }
}

struct Pty {
    _workspace: tempfile::TempDir,
    child: Child,
    master: File,
    slave: File,
    saved: LocalModes,
    err: mpsc::Receiver<String>,
    buf: Vec<u8>,
}

impl Pty {
    fn open(case: &str, w: u16, h: u16) -> Self {
        let (master, slave) = crate::pty::pair(w, h).unwrap();
        fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
        let saved = tcgetattr(&slave).unwrap().local_modes;
        // Exact cursor positions depend on footer height. Don't let the
        // checkout name or branch change how many rows this fixture needs.
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path().join("ion");
        std::fs::create_dir(&cwd).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .current_dir(cwd)
            .args(["--exact", "fixture", "--nocapture"])
            .env("ION_TUI_NATIVE_FIXTURE", case)
            .env(
                "NO_COLOR",
                if case == "palette-disabled" { "1" } else { "" },
            )
            .env_remove("CLICOLOR")
            .env_remove("TMUX")
            .env(
                "COLORTERM",
                if case.starts_with("palette") {
                    "truecolor"
                } else {
                    ""
                },
            )
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, err) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            _workspace: workspace,
            child,
            master,
            slave,
            saved,
            err,
            buf: Vec::new(),
        }
    }

    fn resize(&self, w: u16, h: u16) {
        tcsetwinsize(
            &self.slave,
            Winsize {
                ws_col: w,
                ws_row: h,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
    }

    fn signal(&self, sig: &str) {
        assert!(
            Command::new("kill")
                .args([sig, &self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }

    fn send(&mut self, s: &str) {
        self.master.write_all(s.as_bytes()).unwrap();
    }

    fn until(&mut self, s: &str) -> String {
        let end = Instant::now() + TIMEOUT;
        loop {
            if let Some(i) = self.buf.windows(s.len()).position(|v| v == s.as_bytes()) {
                return String::from_utf8_lossy(&self.buf.drain(..i + s.len()).collect::<Vec<_>>())
                    .into_owned();
            }
            let mut buf = [0; 8192];
            match self.master.read(&mut buf) {
                Ok(n) if n != 0 => self.buf.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let left = end.saturating_duration_since(Instant::now());
                    assert!(
                        !left.is_zero(),
                        "waiting for {s:?}, tail {:?}",
                        String::from_utf8_lossy(&self.buf[self.buf.len().saturating_sub(400)..])
                    );
                    let timeout = Timespec {
                        tv_sec: left.as_secs() as _,
                        tv_nsec: left.subsec_nanos().into(),
                    };
                    match poll(
                        &mut [PollFd::new(&self.master, PollFlags::IN)],
                        Some(&timeout),
                    ) {
                        Ok(_) | Err(rustix::io::Errno::INTR) => {}
                        Err(err) => panic!("{err} waiting for {s:?}"),
                    }
                }
                result => panic!("{result:?} waiting for {s:?}"),
            }
        }
    }

    fn check(&self, s: &str) {
        assert_eq!(self.err.recv_timeout(TIMEOUT).unwrap(), s);
    }

    fn done(&self) {
        self.check("FIXTURE_OK");
        assert_eq!(tcgetattr(&self.slave).unwrap().local_modes, self.saved);
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn markdown_checklist_survives_switching_layouts() {
    let mut pty = Pty::open("markdown", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("show plan\r");
    let inline = pty.until("CHECK_DONE");
    pty.send("\x1b[21~");
    pty.until("\x1b[?1049h");
    let history = pty.until("CHECK_DONE");
    for out in [inline, history] {
        assert!(out.contains("\x1b[4mPLAN_HEAD"), "{out:?}");
        assert!(out.contains("\x1b[9mOLD_STEP"), "{out:?}");
        assert!(out.contains('☐') && out.contains('✓'), "{out:?}");
        assert!(!out.contains("[x]") && !out.contains("[ ]"), "{out:?}");
    }
    pty.send("\x1b[21~");
    pty.until("\x1b[?1049l");
    pty.send("/quit\r");
    pty.done();
}

#[test]
fn zero_pty_size_defaults_to_80x24() {
    for (w, h) in [(0, 0), (0, 40), (100, 0)] {
        let mut pty = Pty::open("geometry", w, h);
        let out = pty.until("\x1b[22;2H\x1b[?25h");
        assert!(out.contains(&"─".repeat(80)));
        pty.send("/quit\r");
        pty.done();
    }
}

#[test]
fn huge_geometry_is_clamped_without_oom() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.resize(u16::MAX, u16::MAX);
    let out = pty.until("\x1b[65533;2H\x1b[?25h");
    assert!(out.contains(&"─".repeat(512)));
    pty.send("/quit\r");
    pty.done();

    let frame = ion_tui::Frame::new(u16::MAX, u16::MAX);
    assert_eq!(frame.size(), (512, 256));
    assert_eq!(frame.cells().len(), 131_072);
}

#[test]
fn inline_resize_clears_old_dock() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("old-draft");
    pty.until("old-draft");
    pty.until("\x1b[?2026l");
    for h in [8, 36] {
        pty.resize(80, h);
        let out = pty.until("\x1b[6;11H\x1b[?25h");
        // With no cursor report the height cut can remove the entire
        // dock. Reserve below the last surviving row instead of erasing it.
        let transition = if h == 8 {
            "\x1b[?2026h\x1b[8;1H\r\n\r\n\r\n\r\n\r\n\x1b[4;1H"
        } else {
            "\x1b[?2026h\x1b[2A\r\x1b[36M"
        };
        let clear = out.find(transition).unwrap_or_else(|| panic!("{out:?}"));
        assert!(clear < out.find("old-draft").unwrap());
        assert!(!out.contains("\x1b[2J") && !out.contains("\x1b[3J"));
        assert!(!out.contains("ion\x1b[0m"));
    }
    pty.resize(65, 36);
    let out = pty.until("\x1b[34;11H\x1b[?25h");
    // No cursor report: reserve all five rows from the cleared line before CUP.
    assert!(
        out.contains("\x1b[2A\r\x1b[36M\r\n\r\n\r\n\r\n\x1b[32;1H"),
        "{out:?}"
    );
    pty.send("\x03");
    pty.until("Draft cleared · Ctrl+- to undo");
    pty.send("\x03");
    pty.done();
}

#[test]
fn system_colors_share_the_cursor_probe_and_preserve_typing() {
    for (case, fg, bg) in [("palette", "fff", "000"), ("palette-full", "000", "fff")] {
        let mut pty = Pty::open(case, 80, 24);
        let setup = pty.until("\x1b[2G\x1b[6n\x1b8");
        assert!(setup.contains("\x1b]11;?"));
        pty.send(&format!("early\x1b]10;rgb:{fg}/{fg}/{fg}\x07\x1b]11;rgb:{bg}/{bg}/{bg}\x1b\\keys\x1b[8;1R\x1b[8;1R\x1b[8;2R"));
        let out = pty.until("earlykeys");
        assert!(out.contains("38;2;"), "{out:?}");
        pty.send("\x1b]4;1;rgb:f/0/0\x07!");
        assert!(!pty.until("!").contains("rgb:"));
        pty.send("\x03");
        pty.until("Draft cleared · Ctrl+- to undo");
        pty.send("\x03");
        pty.done();
    }
}

#[test]
fn submitted_prompts_accent_the_rail_and_text_in_both_terminal_modes() {
    for (case, fg, bg, cyan, expected) in [
        ("palette-prompt", "fff", "000", "0/fff/fff", "0;255;255"),
        (
            "palette-prompt-full",
            "000",
            "fff",
            "0/666/666",
            "0;102;102",
        ),
    ] {
        let mut pty = Pty::open(case, 80, 24);
        pty.until("\x1b[2G\x1b[6n\x1b8");
        pty.send(&format!("\x1b]10;rgb:{fg}/{fg}/{fg}\x07\x1b]11;rgb:{bg}/{bg}/{bg}\x07\x1b]4;6;rgb:{cyan}\x07\x1b[8;1R\x1b[8;1R\x1b[8;2R"));
        pty.send("PROMPT_TEST\r");
        let out = pty.until("REPLIED");
        assert!(
            out.split_once(&format!("\x1b[38;2;{expected}m┃"))
                .is_some_and(|(_, tail)| tail
                    .split("\x1b[0m")
                    .next()
                    .unwrap()
                    .contains("PROMPT_TEST")),
            "{case}: {out:?}"
        );
        assert!(!out.contains("\x1b[48;"), "{case}: {out:?}");
        pty.send("/quit\r");
        pty.done();
    }
}

#[test]
fn missing_or_disabled_colors_leave_the_terminal_in_control() {
    for case in ["palette", "palette-disabled"] {
        let mut pty = Pty::open(case, 80, 24);
        let setup = pty.until("\x1b[2G\x1b[6n\x1b8");
        assert_eq!(setup.contains("\x1b]11;?"), case == "palette");
        pty.send("draft\x1b[8;1R\x1b[8;1R\x1b[8;2R");
        let out = pty.until("draft");
        assert!(!out.contains("38;2;") && out.contains("\x1b[2m"), "{out:?}");
        pty.send("\x03");
        pty.until("Draft cleared · Ctrl+- to undo");
        pty.send("\x03");
        pty.done();
    }
}

#[test]
fn cursor_report_preserves_early_input_and_starts_inline_without_scrolling() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[6n");
    pty.send("early\x1b[8;");
    pty.send("1R\x1b[8;1R\x1b[8;2Rkeys");
    let out = pty.until("\x1b[11;11H\x1b[?25h");
    assert!(out.contains("earlykeys"));
    assert!(out.contains("\x1b[8;1H"));
    assert!(!out.contains('\n'));

    pty.resize(65, 24);
    pty.until("\x1b[6n");
    pty.send("\x1b[1;5R\x1b[3;10R\x1b[12;12R\x1b[12;1R\x1b[12;2R");
    let out = pty.until("\x1b[11;11H\x1b[?25h");
    assert!(out.contains("\x1b[3A\r\x1b[J\x1b[9;1H"));
    assert!(out.contains("earlykeys"));
    assert!(!out.contains('\n'));
    pty.send("\x03");
    pty.until("Draft cleared · Ctrl+- to undo");
    pty.send("\x03");
    pty.done();
}

#[test]
fn resize_can_recover_after_paste_interrupted_the_startup_probe() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[2G\x1b[6n\x1b8");
    pty.send("\x1b[200~draft");
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("\x1b[201~");
    pty.until("draft");
    pty.until("\x1b[?2026l");
    pty.resize(65, 24);
    pty.until("\x1b[2G\x1b[6n\x1b8");
    pty.send("\x1b[12;8R\x1b[12;1R\x1b[12;2R");
    let out = pty.until("\x1b[11;7H\x1b[?25h");
    assert!(out.contains("draft"));
    pty.send("\x03");
    pty.until("Draft cleared · Ctrl+- to undo");
    pty.send("\x03");
    pty.done();
}

#[test]
fn resize_probe_leaves_cursor_shaped_paste_intact() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[6n");
    pty.send("\x1b[8;1R\x1b[8;1R\x1b[8;2R");
    pty.until("\x1b[11;2H\x1b[?25h");
    pty.resize(65, 24);
    pty.until("\x1b[6n");
    pty.send("\x1b[200~draft\x1b[1;1R");
    let out = pty.until("\x1b[22;2H\x1b[?25h");
    assert!(
        out.contains("\x1b[2A\r\x1b[24M\r\n\r\n\r\n\r\n\x1b[20;1H"),
        "{out:?}"
    );
    pty.send("tail\x1b[201~");
    pty.until("[1;1Rtail");
    pty.send("\x03");
    pty.until("Draft cleared · Ctrl+- to undo");
    pty.send("\x03");
    pty.done();
}

#[test]
fn startup_paste_is_bracketed_before_the_cursor_query() {
    let mut pty = Pty::open("paste", 80, 24);
    let setup = pty.until("\x1b[6n");
    assert!(setup.contains("\x1b[?2004h"), "{setup:?}");
    pty.send("\x1b[200~draft\rlast\x1b[201~\x1b[8;1R\x1b[8;1R\x1b[8;2R");
    let out = pty.until("last");
    assert!(out.contains("draft") && !out.contains("REPLIED"), "{out:?}");
    pty.send("\r");
    pty.until("REPLIED");
    pty.send("/quit\r");
    pty.done();
}

#[test]
fn paste_survives_idle_pause() {
    let mut pty = Pty::open("paste", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("\x1b[200~draft");
    thread::sleep(Duration::from_millis(2200));
    pty.send("\nlast\x1b[201~");
    let out = pty.until("last");
    assert!(!out.contains("REPLIED"));
    pty.send("\r");
    pty.until("REPLIED");
    pty.send("/quit\r");
    pty.done();
}

#[test]
fn escape_stops_a_stream_before_the_full_pty_is_drained() {
    let mut pty = Pty::open("stop-full", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("start\r");
    pty.until("LIVE_HEAD");
    pty.signal("-USR1");
    pty.check("OUTPUT_FULL");
    // Cancel the unseen recall, then stop the stream. Only stderr is
    // drained until the session itself reports the stopped outcome.
    pty.send("draft\x12\r\x1b[27u\x1b[27u");
    pty.check("TURN_STOPPED");
    pty.until("draft");
    pty.send("\x15/quit\r");
    pty.done();
}

#[test]
fn sigterm_retries_reset_while_the_pty_is_full() {
    let mut pty = Pty::open("full", 80, 24);
    pty.until(MODE_ON);
    pty.signal("-USR1");
    pty.check("OUTPUT_FULL");
    pty.signal("-TERM");
    // Keep the master paused beyond the old 100 ms write deadline.
    thread::sleep(Duration::from_millis(150));
    assert_ne!(tcgetattr(&pty.slave).unwrap().local_modes, pty.saved);
    pty.until(MODE_OFF);
    pty.until("\x1b[0m\x1b[?25h");
    pty.done();
}

#[test]
fn panic_restores_terminal_before_calling_previous_hook() {
    let mut pty = Pty::open("panic", 80, 24);
    pty.until(MODE_ON);
    pty.signal("-USR1");
    let out = pty.until("PANIC_PRINT");
    assert!(out.contains(MODE_OFF));
    pty.check("PREVIOUS_HOOK");
    pty.check("PREVIOUS_HOOK");
    pty.done();
}

#[test]
fn aborted_paste_drains_slash_quit_then_accepts_live_keys() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("\x1b[200~\x03/quit\r\x1b[201~live");
    pty.until("Paste discarded");
    pty.until("live");
    pty.send("\x03");
    pty.until("Ctrl+- to undo");
    pty.send("/quit\r");
    pty.done();
}

#[test]
fn tall_inline_publication_scrolls_at_the_physical_bottom() {
    let mut pty = Pty::open("geometry", 80, 280);
    let out = pty.until("\x1b[278;2H\x1b[?25h");
    let (_, update) = out.rsplit_once("\x1b[?2026h").unwrap();
    assert!(update.contains("\x1b[280;1H\n") && update.contains("ion\x1b[0m"));
    assert!(!out.contains("\x1b[256;1H\n"));
    pty.send("/quit\r");
    pty.done();
}

#[test]
fn kitty_exit_drains_the_confirming_release_before_restoring_echo() {
    let mut pty = Pty::open("geometry", 80, 24);
    pty.until("\x1b[22;2H\x1b[?25h");
    pty.send("\x1b[99;5u\x1b[99;5:3u");
    pty.until("Press Ctrl+C again to quit");
    pty.send("\x1b[99;5u");
    pty.until("\x1b[<u");
    pty.send("\x1b[99;5:3ushell\n");
    pty.done();
    fcntl_setfl(
        &pty.slave,
        fcntl_getfl(&pty.slave).unwrap() | OFlags::NONBLOCK,
    )
    .unwrap();
    let mut buf = [0; 64];
    let n = pty.slave.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"shell\n");
}

#[test]
fn inline_exit_erases_the_dock_before_restoring_modes() {
    for exit in ["/quit", ""] {
        let mut pty = Pty::open("geometry", 80, 24);
        let rendered = pty.until("\x1b[22;2H\x1b[?25h");
        assert!(rendered.contains("\x1b[24;1H\n") && rendered.contains("ion\x1b[0m"));
        if exit.is_empty() {
            pty.send("\x04");
        } else {
            pty.send(exit);
            pty.until("\x1b[21;7H\x1b[?25h");
            pty.send("\r");
        }
        let out = pty.until("\x1b[?2004l");
        let dock_top = if exit.is_empty() { 20 } else { 19 };
        assert!(out.contains(&format!("\x1b[{dock_top};1H\x1b[J\x1b[?2026l")));
        assert!(!out.contains("\x1b[2J") && !out.contains("\x1b[3J"));
        assert!(!out.contains('\n'));
        pty.done();
    }
}
