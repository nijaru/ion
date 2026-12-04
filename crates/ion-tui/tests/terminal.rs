#![cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#![allow(clippy::unwrap_used)]

use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use ion_runtime::{ModelProvider, Runtime, ScriptedProvider, StreamFuture};
use ion_tui::run_terminal;
use ion_wire::{ContentPart, ModelId, ModelRef, ProviderId, Request, Response, StopReason};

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
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

impl Pty {
    fn open(scenario: &str) -> Self {
        let sh = r#"
            stty rows 24 cols 100 || exit
            mode=$(stty -g) || exit
            printf 'ION_FIXTURE_TTY=%s\n' "$(tty)"
            "$ION_TUI_TEST_BIN" --exact fixture --nocapture || exit
            restored=$(stty -g) || exit
            if [ "$mode" != "$restored" ]; then
                printf 'ION_MODE_CHANGED: %s -> %s\n' "$mode" "$restored"
                exit 1
            fi
            printf 'ION_MODE_RESTORED\n'
        "#;
        let mut cmd = Command::new("script");
        if cfg!(target_os = "macos") {
            cmd.args(["-q", "/dev/null", "/bin/sh", "-c", sh]);
        } else {
            cmd.args(["-q", "-e", "-c", sh, "/dev/null"]);
        }
        let mut child = cmd
            .env("ION_TUI_PTY_FIXTURE", scenario)
            .env("ION_TUI_TEST_BIN", std::env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            rx,
            buf: Vec::new(),
        }
    }

    fn send(&mut self, s: &str) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(s.as_bytes())
            .unwrap();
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

    fn field(&mut self, name: &str) -> String {
        self.wait_for(name);
        self.wait_for("\n").trim().to_owned()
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
    let device = pty.field("ION_FIXTURE_TTY=");
    let pid = pty.field("ION_FIXTURE_PID=");
    pty.wait_for("Ion");
    pty.send("\x03BLOCKPROMPT\r");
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
    let flag = if cfg!(target_os = "macos") {
        "-f"
    } else {
        "-F"
    };
    assert!(
        Command::new("stty")
            .args([flag, &device, "cols", "56"])
            .status()
            .unwrap()
            .success()
    );
    pty.send("\x1b");
    pty.send("[A\x1b[97:65;2u\r");
    pty.wait_for("PTYREPLY");
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    pty.wait_for("ION_FIXTURE_OK");
    pty.wait_for("ION_MODE_RESTORED");
}

#[test]
fn native_pty_queues_followup_and_pops_kitty_in_alt_on_sigquit() {
    let mut pty = Pty::open("followup");
    let pid = pty.field("ION_FIXTURE_PID=");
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
    assert!(
        Command::new("kill")
            .args(["-QUIT", &pid])
            .status()
            .unwrap()
            .success()
    );
    pty.wait_for("\x1b[<u\x1b[?1049l\x1b[<u");
    pty.wait_for("ION_FIXTURE_OK");
    pty.wait_for("ION_MODE_RESTORED");
}
