#![cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#![allow(clippy::unwrap_used)]

#[path = "../../../tests/support/pty.rs"]
mod pty;

#[path = "terminal/repair.rs"]
mod repair;
#[path = "../../../tests/support/shipping.rs"]
mod shipping;

use std::{
    collections::VecDeque,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use ion_agent::{EventStream, ModelProvider, Notice, Runtime, ScriptedProvider, StreamFuture};
use ion_ai::{
    ContentPart, ModelId, ModelRef, ProviderId, Request, Response, StopReason, StreamEvent,
    WireError,
};
use ion_session::{TurnId, TurnOutcome};
use ion_tui::{Decoder, Key, ShadowDiff, TermEvent};
use ion_ui::{Action, Intent, Mode, TuiApp, run_terminal_with_mode};
use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};

#[path = "terminal/resize.rs"]
mod resize;
#[path = "terminal/skills.rs"]
mod skills;
#[path = "terminal/workflow.rs"]
mod workflow;

struct Provider(ScriptedProvider);

impl ModelProvider for Provider {
    fn stream(&self, req: Arc<Request>) -> StreamFuture<'_> {
        let prompt = match req.messages.last().map(|m| m.parts.as_slice()) {
            Some([ContentPart::Text(text)]) => text.as_str(),
            _ => "",
        };
        if req
            .system
            .iter()
            .any(|s| s.starts_with("Summarize the settled transcript"))
            || prompt == "BLOCKPROMPT"
        {
            Box::pin(std::future::pending())
        } else if prompt.starts_with("GATE") {
            let line = "- **check** a long streamed result\n";
            let chunks = match prompt {
                "GATELOAD" => vec![format!("{}HEAD-LIVE", line.repeat(2500))],
                "GATEBURST" => (0..4)
                    .map(|i| format!("{}BATCH-{i}\n", line.repeat(400)))
                    .collect(),
                _ => vec!["HEAD-LIVE".into(), "TAIL-LIVE".into()],
            };
            Box::pin(gated(chunks))
        } else {
            self.0.stream(req)
        }
    }
}

/// Streams a gated tail so resize tests can pause a turn at an observable point:
/// the test waits for HEAD-LIVE, then releases TAIL-LIVE with SIGUSR2.
async fn gated(chunks: Vec<String>) -> Result<EventStream, WireError> {
    use futures_util::stream;
    use tokio::signal::unix::{SignalKind, signal};
    let gate =
        signal(SignalKind::user_defined2()).map_err(|err| WireError::Transport(err.to_string()))?;
    let events = chunks
        .into_iter()
        .map(StreamEvent::TextDelta)
        .chain([StreamEvent::Done(Response {
            parts: vec![ContentPart::Text("STREAMFULL".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        })])
        .enumerate();
    let stream = stream::unfold((events, gate), |(mut events, mut gate)| async move {
        let (step, event) = events.next()?;
        if step > 0 {
            gate.recv().await?;
        }
        Some((Ok::<_, WireError>(event), (events, gate)))
    });
    Ok(Box::pin(stream))
}

#[tokio::test]
async fn fixture() {
    let Ok(scenario) = std::env::var("ION_TUI_PTY_FIXTURE") else {
        return;
    };
    // Stderr is a private pipe, never the PTY. One record per flushed END_SYNC.
    ion_tui::screen::observe_frames(|stamp, outcome| {
        let (w, h) = stamp.size;
        eprintln!(
            "frame {} {} {w} {h} {outcome:?}",
            stamp.sequence, stamp.epoch
        );
    });
    let dir = std::env::current_dir().unwrap();
    match scenario.as_str() {
        "shipping" | "sdk" | "review" => return repair::fixture(&scenario).await,
        "workflow" => return workflow::fixture(&dir).await,
        "workload" => return resize::fixture(&dir).await,
        "skills" => return skills::fixture().await,
        _ => {}
    }
    let resp = if scenario == "compact" {
        Response {
            parts: vec![ContentPart::ToolCall {
                id: "schedule".into(),
                name: "compact".into(),
                args: r#"{"continue_after_compaction":false}"#.parse().unwrap(),
                replay: None,
            }],
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        }
    } else if scenario == "resize" {
        Response {
            parts: vec![ContentPart::Text(format!(
                "WRAPHEAD {} WRAPTAIL",
                "x".repeat(160)
            ))],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }
    } else {
        Response {
            parts: vec![ContentPart::Text("PTYREPLY".into())],
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        }
    };
    let provider = Arc::new(Provider(ScriptedProvider::new([resp])));
    let runtime = Runtime::builder(
        provider.clone(),
        ModelRef {
            provider: ProviderId("fixture".into()),
            model: ModelId("fixture".into()),
        },
    )
    .cwd(&dir);
    let runtime = match scenario.as_str() {
        "phone" => runtime.context_window(262_000).effort(ion_ai::Effort::High),
        "compact" => runtime.tools(vec![Arc::new(ion_agent::CompactTool)]),
        _ => runtime,
    }
    .build()
    .unwrap();
    let session = if scenario == "resume" {
        let path = dir.join("journal.db");
        seed_paused(&path);
        runtime.open_existing(path).await.unwrap()
    } else {
        runtime.open_memory().await.unwrap()
    };
    println!("ION_FIXTURE_PID={}", std::process::id());
    let mode = if scenario == "followup" {
        Mode::Fullscreen
    } else {
        Mode::Inline
    };
    match run_terminal_with_mode(&session, mode).await {
        Ok(()) | Err(ion_ui::TuiError::Signal(131 | 143)) => {}
        Err(err) => panic!("{err}"),
    }
    if scenario == "compact" {
        assert!(!session.status_detail().await.unwrap().compacting);
        let records = session.page(ion_session::Seq(0), 32).await.unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r.entry, ion_session::Entry::TurnStarted { .. }))
                .count(),
            1
        );
        assert!(
            !records
                .iter()
                .any(|r| matches!(r.entry, ion_session::Entry::Compaction { .. }))
        );
    }
    if scenario == "detach" {
        assert!(session.client().status().await.unwrap().1.is_some());
    }
    session
        .close_with(ion_agent::CloseMode::StopAndJoin)
        .await
        .unwrap();

    let requests = provider.0.requests();
    let expected = match scenario.as_str() {
        "followup" => Some("FOLLOWUP\n\nexisting draft"),
        "editor" => Some("draAft\nlast"),
        "compact" => Some("COMPACT"),
        _ => None,
    };
    if let Some(expected) = expected {
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].messages.last().unwrap().parts,
            [ContentPart::Text(expected.into())]
        );
    } else if scenario == "resize" {
        // Gated turns bypass the script, so only the seed prompt is recorded.
        assert_eq!(
            requests[0].messages.last().unwrap().parts,
            [ContentPart::Text("SEEDWRAP".into())]
        );
    } else {
        assert!(requests.is_empty());
    }
    println!("ION_FIXTURE_OK");
}

fn seed_paused(path: &std::path::Path) {
    use ion_ai::{Message, Role};
    use ion_session::{Authority, Event, Journal, SessionId, SqliteJournal, TurnMachine, WallMs};

    let mut db = SqliteJournal::open_new(path, SessionId("refused".into())).unwrap();
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("paused prompt".into())],
            },
            authority: Authority::new(
                ModelRef {
                    provider: ProviderId("original".into()),
                    model: ModelId("original".into()),
                },
                Vec::new(),
                [0; 32],
            ),
            wall_ms: WallMs(0),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
}

const END_SYNC: &str = "\x1b[?2026l";

struct Completion {
    sequence: u64,
    epoch: u64,
    size: (u16, u16),
    painted: bool,
}

struct Pty {
    home: tempfile::TempDir,
    child: Child,
    master: File,
    slave: File,
    saved: LocalModes,
    rx: mpsc::Receiver<Vec<u8>>,
    frames: mpsc::Receiver<Completion>,
    consumed: u64,
    epoch: u64,
    buf: Vec<u8>,
    parser: vt100::Parser,
}

impl Pty {
    fn open(scenario: &str) -> Self {
        Self::at_height(scenario, 24)
    }

    fn at_height(scenario: &str, height: u16) -> Self {
        // Keep the workspace alive until after the child and its SQLite readers exit.
        let home = tempfile::tempdir().unwrap();
        let (master, slave) = crate::pty::pair(100, height).unwrap();
        let saved = tcgetattr(&slave).unwrap().local_modes;
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env_clear()
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("PATH", "/usr/bin:/bin")
            .current_dir(home.path());
        let mut child = cmd
            .args(["--exact", "fixture", "--nocapture"])
            .env("ION_TUI_PTY_FIXTURE", scenario)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = child.stderr.take().unwrap();
        let (report, frames) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let parts = line.split_whitespace().collect::<Vec<_>>();
                let ["frame", seq, epoch, w, h, outcome] = parts.as_slice() else {
                    eprintln!("{line}");
                    continue;
                };
                if report
                    .send(Completion {
                        sequence: seq.parse().unwrap(),
                        epoch: epoch.parse().unwrap(),
                        size: (w.parse().unwrap(), h.parse().unwrap()),
                        painted: *outcome == "Painted",
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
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
            home,
            child,
            master,
            slave,
            saved,
            rx,
            buf: Vec::new(),
            frames,
            epoch: 0,
            consumed: 0,
            parser: vt100::Parser::new(height, 100, 0),
        }
    }

    fn send(&mut self, s: &str) {
        self.master.write_all(s.as_bytes()).unwrap();
    }

    fn resize(&mut self, cols: u16, rows: u16) -> String {
        assert_ne!(self.parser.screen().size(), (rows, cols));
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
        // Pair the two streams by sequence, not arrival time. Parse buffered
        // old paints at their original size, including a partially read frame.
        let end = Instant::now() + Duration::from_secs(10);
        let mut output = String::new();
        loop {
            let frame = self
                .frames
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap();
            if frame.sequence <= self.consumed {
                self.epoch = frame.epoch;
                continue;
            }
            assert_eq!(frame.sequence, self.consumed + 1);
            let requested = frame.size == (cols, rows) && frame.epoch > self.epoch;
            if requested && self.parser.screen().size() != (rows, cols) {
                self.parser.screen_mut().set_size(rows, cols);
            }
            output.push_str(&self.wait_for(END_SYNC));
            if requested && frame.painted {
                self.epoch = frame.epoch;
                return output;
            }
        }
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

    fn wait_visible(&mut self, text: &str) -> String {
        let mut output = String::new();
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            output.push_str(&self.wait_for("\x1b[?2026l"));
            let screen = self.parser.screen().contents();
            if screen.contains(text) {
                return output;
            }
            assert!(Instant::now() < end, "waiting for {text:?}: {screen}");
        }
    }

    // A restored draft is editable before the stop receipt arrives.
    fn wait_idle(&mut self) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let screen = self.parser.screen().contents();
            if ![
                " Working",
                " Stopping",
                " Finishing…",
                " Compacting context",
            ]
            .iter()
            .any(|s| screen.contains(s))
            {
                return;
            }
            assert!(Instant::now() < end, "waiting for idle: {screen}");
            self.wait_for(END_SYNC);
        }
    }

    fn wait_for(&mut self, s: &str) -> String {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(i) = self.buf.windows(s.len()).position(|v| v == s.as_bytes()) {
                let bytes = self.buf.drain(..i + s.len()).collect::<Vec<_>>();
                self.parser.process(&bytes);
                let output = String::from_utf8_lossy(&bytes).into_owned();
                self.consumed += output.matches(END_SYNC).count() as u64;
                return output;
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
fn slow_confirmation_keys_survive_separate_terminal_reads() {
    let mut pty = Pty::open("resize");
    pty.wait_visible("fixture");
    pty.send("SEEDWRAP\r");
    pty.wait_visible("WRAPTAIL");
    pty.wait_idle();
    // Delay the user, not the assertion: start each pause after the prompt
    // is visible and cross the old 500 ms deadline on the real input clock.
    pty.send("\x1b[27u");
    pty.wait_visible("Press Esc again to branch");
    thread::sleep(Duration::from_millis(600));
    pty.send("\x1b[27u");
    pty.wait_visible("Fork session");
    pty.send("\x1b[27u\x03");
    pty.wait_visible("Press Ctrl+C again to quit");
    thread::sleep(Duration::from_millis(600));
    pty.send("\x03");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn picker_claims_input_before_an_inflight_admission_completes() {
    for (request, title, draft) in [
        ("/resume\r", "Sessions · folder (loading)", ""),
        ("/model\r", "Model", ""),
        ("draft\x0c", "Model", "draft"),
    ] {
        let mut app = TuiApp::new(80, 24);
        let mut out = ShadowDiff::new(Vec::new());
        let mut dec = Decoder::default();
        for event in dec.feed(b"first\r") {
            app.step(event, None).unwrap();
        }
        assert!(matches!(app.next_action(), Some(Action::Submit { .. })));

        // Leave the admission in flight while draining more than one batch of input.
        let mut events: VecDeque<_> = dec.feed(request.as_bytes()).into();
        events.extend(dec.feed(b"type\x1b[200~ pasted\x1b[201~\r"));
        while !events.is_empty() {
            app.pump(&mut events, Instant::now(), &mut out).unwrap();
        }
        let frame: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
        assert!(frame.contains(title));
        assert!(frame.contains("type pasted"));
        assert_eq!(app.composer().text(), draft);
        app.step(TermEvent::Key(Key::Ctrl('c')), None).unwrap();
        assert_eq!(app.next_action(), None);
        app.step(TermEvent::Key(Key::Char('!')), None).unwrap();
        assert_eq!(app.composer().text(), format!("{draft}!"));
        app.admitted(TurnId(1));
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn input_drained_after_settlement_cannot_overtake_a_follow_up() {
    let mut app = TuiApp::new(80, 24);
    let mut out = ShadowDiff::new(Vec::new());
    app.admitted(TurnId(1));
    app.step(TermEvent::Paste("older".into()), None).unwrap();
    app.step(TermEvent::Key(Key::AltEnter), None).unwrap();
    app.notice(Notice::TurnSettled {
        continuation: None,
        rev: ion_session::Seq(0),
        turn: TurnId(1),
        outcome: TurnOutcome::Completed,
    })
    .unwrap();
    let mut events = VecDeque::from([TermEvent::Paste("newer".into()), TermEvent::Key(Key::Enter)]);
    app.pump(&mut events, Instant::now(), &mut out).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::FollowUp,
            text: "older".into()
        })
    );
    app.admitted(TurnId(2));
    app.notice(Notice::TurnSettled {
        continuation: None,
        rev: ion_session::Seq(0),
        turn: TurnId(2),
        outcome: TurnOutcome::Completed,
    })
    .unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::FollowUp,
            text: "newer".into()
        })
    );
}

/// Measure through the synchronized frame containing each new character,
/// including PTY round trip and parser, not emulator paint or display latency.
#[test]
#[ignore = "manual PTY latency measurement; run with --release --ignored --nocapture"]
fn typing_with_a_large_live_answer() {
    let mut pty = Pty::open("latency");
    pty.wait_visible("fixture");
    pty.send("GATELOAD\r");
    // The provisional display is a bounded prefix of the full delta.
    pty.wait_visible("check a long streamed");
    let mut draft = String::from("draft-");
    pty.send(&draft);
    pty.wait_visible(&draft);
    let mut samples = Vec::new();
    let mut bytes = 0;
    for i in 0..60 {
        let ch = char::from(b'a' + i % 26);
        draft.push(ch);
        let start = Instant::now();
        pty.send(&ch.to_string());
        bytes += pty.wait_visible(&draft).len();
        samples.push(start.elapsed().as_micros());
    }
    samples.sort_unstable();
    eprintln!(
        "key-to-frame us: p50={} p95={} max={} output_bytes={bytes}",
        samples[29], samples[56], samples[59]
    );
    pty.resize(80, 20);
    assert!(pty.parser.screen().contents().contains(&draft));
    pty.send("\x1b[27u");
    pty.wait_visible("Turn stopped");
    assert!(pty.parser.screen().contents().contains(&draft));
    pty.signal("-TERM");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn quitting_the_view_leaves_running_work_with_the_embedding_host() {
    let mut pty = Pty::open("detach");
    pty.wait_for("fixture · default");
    pty.send("GATE\r");
    pty.wait_visible("HEAD-LIVE");
    pty.send("/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn phone_resize_preserves_draft_context_and_effort() {
    let mut pty = Pty::open("phone");
    pty.wait_for("fixture · high");
    pty.send("draft");
    pty.wait_for("draft");
    let out = pty.resize(22, 44);
    assert!(out.contains("draft") && out.contains("0.0%/262k"));
    assert!(pty.parser.screen().contents().contains("fixture · high"));
    let out = pty.resize(100, 24);
    assert!(out.contains("draft") && out.contains("fixture · high"));
    pty.send("\x03/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn phone_reflows_a_submitted_prompt_and_keeps_draft_lines_adjacent() {
    let mut pty = Pty::open("phone");
    pty.wait_visible("fixture · high");
    pty.send("\x1b[21~");
    pty.wait_for("\x1b[?1049h");
    pty.send("GATE abcdefgh\u{2003}bravo\r");
    pty.wait_visible("HEAD-LIVE");
    pty.send("\x1b[200~12345678901234567890 \nnext\x1b[201~");
    pty.wait_visible("next");
    for cols in [22, 80, 22] {
        pty.resize(cols, 32);
        let prompt = if cols == 22 {
            "┃ bravo"
        } else {
            "┃ GATE abcdefgh\u{2003}bravo"
        };
        assert!(pty.parser.screen().contents().contains(prompt));
        let screen = pty.parser.screen();
        let frame = screen.contents();
        assert!(frame.contains("HEAD-LIVE"), "{frame}");
        let (y, x) = screen.cursor_position();
        let lines = screen.rows(0, cols).collect::<Vec<_>>();
        assert_eq!(
            lines[y as usize - 1].trim(),
            "12345678901234567890",
            "{frame}"
        );
        assert_eq!(lines[y as usize].trim(), "next", "{frame}");
        assert_eq!(x, 5);
    }
    pty.signal("-TERM");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn native_pty_preserves_draft_across_disclosure_and_resize_and_restores_on_sigterm() {
    let mut pty = Pty::open("editor");
    pty.wait_for("ion\x1b[0m");
    pty.send("BLOCKPROMPT\r");
    pty.wait_for("BLOCKPROMPT");
    pty.send("\x1b[200~draft\nlast\x1b[20");
    pty.send("1~\x1b[D");
    pty.wait_for("last");
    pty.send("\x1b[27u");
    pty.wait_visible("Turn stopped");
    pty.send("\x0f");
    assert!(
        !pty.wait_visible("Tool output expanded")
            .contains("\x1b[?1049")
    );
    pty.send("\x0f");
    assert!(
        !pty.wait_visible("Tool output collapsed")
            .contains("\x1b[?1049")
    );
    pty.send("\x1b[21~");
    pty.wait_for("\x1b[?1049h\x1b[>7u");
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
fn escape_in_fullscreen_find_keeps_working_then_stop_restores_followup() {
    let mut pty = Pty::open("followup");
    pty.wait_for("\x1b[?25h");
    pty.send("BLOCKPROMPT\r");
    pty.wait_for("Working");
    pty.send("FOLLOWUP\x1b[13;3u");
    pty.wait_for("Follow-up:");
    pty.wait_for("FOLLOWUP");
    pty.send("existing draft\x1bb");
    pty.wait_for("\x1b[22;11H\x1b[?25h");

    pty.send("\x1b[102;6u");
    pty.wait_for("\x1b[?25l");
    pty.wait_for("\x1b[?2026l");
    pty.send("\x1b");
    let out = pty.wait_for("\x1b[22;11H\x1b[?25h");
    assert!(!out.contains("\x1b[?1049l"));
    assert!(!out.contains("Stopping"));
    assert!(out.contains("Working"));
    pty.send("\x1b");
    let out = pty.wait_visible("prompt restored");
    assert!(!out.contains("PTYREPLY"));
    pty.wait_idle();
    pty.send("\r");
    pty.wait_for("PTYREPLY");
    pty.signal("-QUIT");
    pty.wait_for("\x1b[<u\x1b[?1049l\x1b[<u");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn compaction_accepts_input_holds_the_queue_and_can_be_stopped() {
    let mut pty = Pty::open("compact");
    pty.wait_for("ion\x1b[0m");
    pty.send("COMPACT\r");
    pty.wait_for("Compacting context");
    pty.send("after compact\x1b[13;3u");
    pty.wait_visible("1 queued");
    pty.send("\x1b");
    pty.wait_visible("prompt restored");
    assert!(pty.parser.screen().contents().contains("after compact"));
    pty.wait_idle();
    pty.send("\x03");
    pty.wait_visible("Draft cleared · Ctrl+- to undo");
    pty.send("/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn resume_mismatch_keeps_terminal_open_and_preserves_the_draft() {
    let mut pty = Pty::open("resume");
    pty.wait_for("type /recover to recover");
    pty.send("/recover\rkeep this");
    let out = pty.wait_for("Resume refused: authority mismatch");
    assert!(out.contains("keep"));
    pty.send("\x0aand this");
    let out = pty.wait_for("\x1b[22;10H\x1b[?25h");
    assert!(out.contains("and"));
    assert!(pty.parser.screen().contents().contains("keep this"));
    pty.signal("-TERM");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
