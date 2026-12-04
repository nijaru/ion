#![cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#![allow(clippy::unwrap_used)]

use std::{
    fs::File,
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use ion_runtime::{ModelProvider, Runtime, ScriptedProvider, StreamFuture};
use ion_tui::run_terminal;
use ion_wire::{ContentPart, ModelId, ModelRef, ProviderId, Request, Response, StopReason};
use rustix::{
    fs::{Mode as Perms, OFlags, open},
    io::{FdFlags, fcntl_getfd, fcntl_setfd},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize},
};

struct Provider(ScriptedProvider);

impl ModelProvider for Provider {
    fn stream(&self, req: Request) -> StreamFuture<'_> {
        if req.messages.last().is_some_and(|msg| {
            matches!(msg.parts.as_slice(), [ContentPart::Text(text)] if text == "BLOCKPROMPT")
        }) {
            Box::pin(std::future::pending())
        } else {
            self.0.stream(req)
        }
    }
}

#[tokio::test]
async fn fixture() {
    let Ok(scenario) = std::env::var("ION_TUI_PTY_FIXTURE") else {
        return;
    };
    let expected = if scenario == "followup" {
        "FOLLOWUP"
    } else {
        "draAft\nlast"
    };
    let provider = Arc::new(Provider(ScriptedProvider::new([Response {
        parts: vec![ContentPart::Text("PTYREPLY".into())],
        stop: StopReason::EndTurn,
        usage: Default::default(),
        response_id: None,
    }])));
    let runtime = Runtime::builder(
        provider.clone(),
        ModelRef {
            provider: ProviderId("fixture".into()),
            model: ModelId("fixture".into()),
        },
    )
    .build()
    .unwrap();
    let session = runtime.open_memory().await.unwrap();
    println!("ION_FIXTURE_PID={}", std::process::id());
    run_terminal(&session).await.unwrap();
    session.close().await.unwrap();

    let requests = provider.0.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages.last().unwrap().parts,
        [ContentPart::Text(expected.into())]
    );
    println!("ION_FIXTURE_OK");
}

struct Pty {
    child: Child,
    master: File,
    slave: File,
    saved: LocalModes,
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

impl Pty {
    fn open(scenario: &str) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        fcntl_setfd(&master, fcntl_getfd(&master).unwrap() | FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let path = ptsname(&master, Vec::new()).unwrap();
        let slave = File::from(
            open(
                path,
                OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
                Perms::empty(),
            )
            .unwrap(),
        );
        tcsetwinsize(
            &slave,
            Winsize {
                ws_col: 100,
                ws_row: 24,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        let saved = tcgetattr(&slave).unwrap().local_modes;
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixture", "--nocapture"])
            .env("ION_TUI_PTY_FIXTURE", scenario)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let master = File::from(master);
        let mut reader = master.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            master,
            slave,
            saved,
            rx,
            buf: Vec::new(),
        }
    }

    fn send(&mut self, s: &str) {
        self.master.write_all(s.as_bytes()).unwrap();
    }

    fn resize(&self, cols: u16, rows: u16) {
        tcsetwinsize(
            &self.slave,
            Winsize {
                ws_col: cols,
                ws_row: rows,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        self.signal("-WINCH");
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

    fn wait_for(&mut self, s: &str) -> String {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(i) = self.buf.windows(s.len()).position(|v| v == s.as_bytes()) {
                return String::from_utf8_lossy(&self.buf.drain(..i + s.len()).collect::<Vec<_>>())
                    .into_owned();
            }
            match self
                .rx
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(bytes) => self.buf.extend(bytes),
                Err(err) => panic!(
                    "waiting for {s:?}: {err}\n{}",
                    String::from_utf8_lossy(&self.buf)
                ),
            }
        }
    }

    fn finish(mut self) {
        assert!(self.child.wait().unwrap().success());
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
fn native_pty_preserves_draft_across_disclosure_and_resize_and_restores_on_sigterm() {
    let mut pty = Pty::open("editor");
    pty.wait_for("Ion");
    pty.send("BLOCKPROMPT\r");
    pty.wait_for("BLOCKPROMPT");
    pty.send("\x1b[200~draft\nlast\x1b[20");
    pty.send("1~\x1b[D");
    pty.wait_for("last");
    pty.send("\x03");
    pty.wait_for("Turn stopped");
    pty.send("\x0f");
    pty.wait_for("\x1b[?1049h\x1b[>5u");
    pty.send("\x0f");
    pty.wait_for("\x1b[<u\x1b[?1049l");
    pty.send("\x1b[21~");
    pty.wait_for("\x1b[?1049h\x1b[>5u");
    pty.send("\x1b[13;2u\x7f\x1b[13;\x1b[21~");
    pty.wait_for("\x1b[<u\x1b[?1049l");
    pty.resize(56, 24);
    pty.send("\x1b");
    pty.send("[A\x1b[97:65;2u\r");
    pty.wait_for("PTYREPLY");
    pty.signal("-TERM");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn native_pty_queues_followup_and_pops_kitty_in_alt_on_sigquit() {
    let mut pty = Pty::open("followup");
    pty.wait_for("Ion");
    pty.send("BLOCKPROMPT\r");
    pty.wait_for("BLOCKPROMPT");
    pty.send("FOLLOWUP\x1b[13;3u");
    pty.wait_for("Prompt queued");
    pty.send("\x03");
    pty.wait_for("PTYREPLY");
    pty.send("\x0f");
    pty.wait_for("\x1b[?1049h\x1b[>5u");
    pty.send("\x1b[");
    pty.signal("-QUIT");
    pty.wait_for("\x1b[<u\x1b[?1049l\x1b[<u");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
