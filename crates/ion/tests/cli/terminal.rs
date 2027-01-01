use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
};

use ion_ai::{Effort, http::WireFormat};
use ion_harness::config::{Config, ConfigError, IonHome, Route};
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    termios::{LocalModes, tcgetattr},
};

use super::*;

#[path = "terminal/acp.rs"]
mod acp;
#[path = "terminal/agents.rs"]
mod agents;
#[path = "terminal/auth.rs"]
mod auth;
#[path = "terminal/compaction.rs"]
mod compaction;
#[path = "terminal/decisions.rs"]
mod decisions;
#[path = "terminal/editor.rs"]
mod editor;
#[path = "terminal/find.rs"]
mod find;
#[path = "terminal/images.rs"]
mod images;
#[path = "terminal/mcp.rs"]
mod mcp;
#[path = "terminal/program_resume.rs"]
mod program_resume;
#[path = "terminal/progress.rs"]
mod progress;
#[path = "terminal/recovery.rs"]
mod recovery;
#[path = "terminal/routes.rs"]
mod routes;
#[path = "terminal/session_ids.rs"]
mod session_ids;
#[path = "terminal/sessions.rs"]
mod sessions;
#[path = "terminal/shell.rs"]
mod shell;
#[path = "terminal/skills.rs"]
mod skills;

#[tokio::test]
async fn interactive_workspace_prompt_keeps_warnings_off_stderr() {
    let cli = Cli::new();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    fs::write(cli.path().join("AGENTS.md"), [0xff]).unwrap();
    let log = cli.path().join("stderr");
    let mut tty = Pty::open(
        cli.cmd(["--no-session"])
            .stderr(File::create(&log).unwrap()),
    );
    tty.ready().await;
    tty.send("/quit\r").await;
    tty.done().await;
    let err = fs::read_to_string(log).unwrap();
    assert!(!err.contains("AGENTS.md"), "{err}");
}

fn done(text: &str) -> [Value; 2] {
    [
        json!({"choices":[{"index":0,"delta":{"content":text}}]}),
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    ]
}

fn fullscreen(cli: &Cli, sock: &TcpListener) -> Command {
    save(cli, vec![route("local", sock.local_addr().unwrap())]);
    cli.cmd(["--no-session", "--fullscreen"])
}

#[tokio::test]
async fn wide_tmux_draft_has_room_to_reflow_before_the_resize_event() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    for (cols, rows, framed) in [(220, 20, false), (220, 10, false), (90, 20, true)] {
        let mut cmd = cli.cmd(["--no-session", "--inline"]);
        cmd.env("TMUX", "fixture");
        let mut tty = Pty::sized(&mut cmd, None, cols, rows);
        tty.ready().await;
        tty.send("draft-界").await;
        tty.until_frame("editable draft and footer", |frame| {
            frame.contains("draft-界") && frame.contains("local/")
        })
        .await;
        let frame = tty.parser.screen().contents();
        assert_eq!(frame.contains("────"), framed, "{frame}");
        let footer = frame.lines().find(|line| line.contains("local/")).unwrap();
        assert!(
            footer.chars().count().div_ceil(22) < usize::from(rows),
            "{frame}"
        );
        tty.send("\x15/quit\r").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn tmux_scrolls_long_drafts_without_truncating_the_request() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut cmd = cli.cmd(["--no-session", "--inline"]);
    cmd.env("TMUX", "fixture");
    let mut tty = Pty::sized(&mut cmd, None, 120, 24);
    tty.ready().await;
    let draft = format!("first\n{}last", format!("{}\n", "q".repeat(90)).repeat(3));
    tty.send(&draft).await;
    tty.until_visible("last").await;
    let frame = tty.parser.screen().contents();
    assert!(frame.contains('↑') && !frame.contains("first"), "{frame}");
    tty.send("\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        draft
    );
    respond(&mut conn, &done("received")).await;
    tty.until_visible("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn word_cut_crosses_a_trailing_hebrew_apostrophe() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    tty.send("keep ג'\x17").await;
    tty.until_frame("cut apostrophe", |frame| {
        frame.contains("keep ג") && !frame.contains("keep ג'")
    })
    .await;
    tty.send("\x17replacement\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "keep replacement"
    );
    respond(&mut conn, &done("received")).await;
    tty.until("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn character_jumps_skip_hidden_paste_matches_in_both_directions() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    let text = "x paste y\n".repeat(18);
    tty.send(&format!("start y \x1b[200~{text}\x1b[201~ end xyz"))
        .await;
    tty.until_visible("start y [Paste · 18 lines] end xyz")
        .await;
    tty.send("\x01\x1dx>\x1b[93;7uy<\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        format!("start <y {text} end >xyz")
    );
    respond(&mut conn, &done("paste received")).await;
    tty.until("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn idle_quit_confirmation_expires_on_screen_and_rearms_on_the_next_press() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    tty.send("draft\x03").await;
    let prompt = "Press Ctrl+C again to quit";
    tty.until_visible(prompt).await;
    tty.until_frame("expired quit confirmation", |s| {
        !s.contains(prompt) && !s.contains("Draft cleared")
    })
    .await;
    tty.send("\x03").await;
    tty.until_visible(prompt).await;
    tty.send("\x03").await;
    tty.done().await;
}

#[tokio::test]
async fn stalled_paste_can_be_discarded_without_executing_or_clearing_the_draft() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    tty.send("before\x1b[200~/quit\r!!touch unexpected\r\x1b[20")
        .await;
    tty.until_visible("Receiving paste…").await;
    tty.send("\x1b[99;5:1u").await;
    tty.until_frame("quarantine discarded", |s| {
        s.contains("Paste discarded")
            && s.contains("before")
            && !s.contains("Receiving paste")
            && !s.contains("unexpected")
            && !s.contains("Press Ctrl+C")
    })
    .await;
    tty.send(" after\r").await;
    let req = timeout(WAIT, request(&sock, &done("received")))
        .await
        .unwrap();
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "before after"
    );
    tty.until_idle("received").await;
    assert!(!cli.path().join("unexpected").exists());
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn inline_publication_resumes_after_backpressure_with_the_next_draft_intact() {
    let sock = listen().await;
    let cli = Cli::new();
    save(&cli, vec![route("local", sock.local_addr().unwrap())]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--inline"]));
    tty.ready().await;
    let text = "large input 界 ".repeat(4096);
    tty.send(&format!("\x1b[200~{text}\x1b[201~\r")).await;
    // Withhold reads while the prompt exceeds both the publication budget
    // and the PTY queue. Admission must not depend on draining the display.
    let (mut conn, req) = sessions::request(&sock).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        text
    );
    tty.send("next draft").await;
    sessions::say(&mut conn, "published answer").await;
    tty.until_frame("reply and draft", |frame| {
        frame.contains("published answer") && frame.contains("next draft")
    })
    .await;
    tty.send("\x15/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn paste_spanning_reads_keeps_the_following_keystrokes() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    let text = "pasted line\n".repeat(900);
    tty.send(&format!("\x1b[200~{text}\x1b[201~suffix\r")).await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        format!("{text}suffix")
    );
    respond(&mut conn, &done("paste received")).await;
    tty.until("received").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn fullscreen_keeps_draft_during_stream_and_restores_terminal() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut cmd = fullscreen(&cli, &sock);
    let mut tty = Pty::open(&mut cmd);
    tty.ready().await;
    tty.send("hello\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "hello"
    );
    conn.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut reply = String::new();
    for (chunk, visible, keys) in [
        ("**First** `paragraph`", "First paragraph", "still "),
        (" continues.\n\n```rust\nlet x = 1;", "let x = 1;", "edit"),
        (
            "\nlet y = x + 1;\n```\n\n- **Final** `line`",
            "• Final line",
            "ing",
        ),
    ] {
        let delta = json!({"choices":[{"index":0,"delta":{"content":chunk}}]});
        conn.write_all(format!("data: {delta}\n\n").as_bytes())
            .await
            .unwrap();
        reply.push_str(chunk);
        tty.until_visible(visible).await;
        tty.send(keys).await;
    }
    tty.until_visible("still editing").await;
    let stop = json!({"choices":[{"index":0,"finish_reason":"stop"}]});
    conn.write_all(format!("data: {stop}\n\ndata: [DONE]\n\n").as_bytes())
        .await
        .unwrap();
    conn.shutdown().await.unwrap();
    tty.until_idle("• Final line").await;
    let screen = tty.parser.screen().contents();
    assert_eq!(screen.matches("• Final line").count(), 1, "{screen}");
    tty.send("\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    let messages = req["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["content"], reply);
    assert_eq!(messages.last().unwrap()["content"], "still editing");
    tty.send("@nothinghere").await;
    tty.until_visible("No matching files").await;
    tty.send("\x1b[27u").await;
    tty.until_frame("dismissed completion", |frame| {
        frame.contains("@nothinghere")
            && frame.contains("Working")
            && !frame.contains("No matching files")
    })
    .await;
    tty.send("\x15").await;
    tty.send("\x1b").await;
    tty.until("Turn stopped").await;
    tty.send("/quit\r").await;
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
}

#[tokio::test]
async fn fullscreen_steers_the_active_turn_and_holds_follow_up_until_settlement() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    tty.send("first\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    read_request(&mut conn).await;
    tty.send("discard steer\rdiscard follow-up\x1b\r").await;
    tty.until_frame("both messages queued", |frame| {
        frame.contains("Alt+↑ restore unsent")
            && frame.contains("Follow-up: discard follow-up")
            && frame
                .lines()
                .any(|line| line.trim() == "Steer: discard steer")
    })
    .await;
    let frame = tty.parser.screen().contents();
    assert!(frame.contains("2 queued"), "{frame}");
    // Both drafts are still editable while the first request is stalled.
    tty.send("\x1b[1;3A").await;
    tty.until_frame("both drafts restored", |frame| {
        !frame.contains("Steer: discard steer")
            && !frame.contains("Follow-up: discard follow-up")
            && frame.lines().any(|line| line.trim() == "discard steer")
            && frame.lines().any(|line| line.trim() == "discard follow-up")
            && !frame.contains("Alt+↑ restore")
    })
    .await;
    // Clear the restored multiline draft with editing keys, not stop.
    tty.send("\x15\x7f\x7f\x15correction\rlater\x1b\r").await;
    tty.until_frame("edited queue", |frame| {
        frame.contains("Steer: correction")
            && frame.contains("Follow-up: later")
            && !frame.contains("┃ correction")
    })
    .await;
    respond(&mut conn, &done("initial")).await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "correction"
    );
    let users: Vec<_> = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(users, ["first", "correction"]);
    tty.until_frame("admitted correction", |frame| {
        frame.lines().any(|line| line.trim() == "┃ correction")
    })
    .await;
    let frame = tty.parser.screen().contents();
    assert!(
        !frame.lines().any(|line| line.trim() == "Steer: correction"),
        "{frame}"
    );
    assert!(
        frame.contains("Follow-up: later") && frame.contains("1 queued"),
        "{frame}"
    );
    assert!(
        frame.find("initial").unwrap() < frame.find("correction").unwrap(),
        "{frame}"
    );
    respond(&mut conn, &done("corrected")).await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "later"
    );
    tty.send("retained\x1b\r\x1b").await;
    tty.until_visible("queued prompt restored").await;
    tty.until_idle("Turn stopped").await;
    tty.send(" edited\r").await;
    let req = timeout(WAIT, request(&sock, &done("final"))).await.unwrap();
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "retained edited"
    );
    tty.until("final").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

#[tokio::test]
async fn fullscreen_restores_follow_up_on_output_limit_instead_of_dispatching_it() {
    let sock = listen().await;
    let cli = Cli::new();
    let mut tty = Pty::open(&mut fullscreen(&cli, &sock));
    tty.ready().await;
    tty.send("first\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    read_request(&mut conn).await;
    tty.send("later\x1b\r").await;
    tty.until("queued").await;
    let mut events = done("partial");
    events[1]["choices"][0]["finish_reason"] = json!("length");
    respond(&mut conn, &events).await;
    tty.until("restored").await;
    tty.send(" revised\r").await;
    let req = timeout(WAIT, request(&sock, &done("final"))).await.unwrap();
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "later revised"
    );
    tty.until("final").await;
    tty.send("/quit\r").await;
    tty.done().await;
}

struct Pty {
    child: Child,
    master: File,
    slave: File,
    saved: LocalModes,
    parser: vt100::Parser,
    buf: Vec<u8>,
}

impl Pty {
    fn open(cmd: &mut Command) -> Self {
        Self::with_stdin(cmd, None)
    }

    fn with_stdin(cmd: &mut Command, stdin: Option<Stdio>) -> Self {
        Self::sized(cmd, stdin, 100, 30)
    }

    fn sized(cmd: &mut Command, stdin: Option<Stdio>, cols: u16, rows: u16) -> Self {
        let (master, slave) = crate::pty::pair(cols, rows).unwrap();
        fcntl_setfl(&master, fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK).unwrap();
        let saved = tcgetattr(&slave).unwrap().local_modes;
        let child = cmd
            .stdin(stdin.unwrap_or_else(|| slave.try_clone().unwrap().into()))
            .stdout(slave.try_clone().unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            master,
            slave,
            saved,
            parser: vt100::Parser::new(rows, cols, 0),
            buf: Vec::new(),
        }
    }

    async fn send(&self, s: &str) {
        let mut bytes = s.as_bytes();
        timeout(WAIT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            while !bytes.is_empty() {
                match (&self.master).write(bytes) {
                    Ok(n) if n > 0 => bytes = &bytes[n..],
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        poll.tick().await;
                    }
                    res => panic!("terminal write: {res:?}"),
                }
            }
        })
        .await
        .unwrap();
    }

    // Legacy CR has no release event. Move to the end of the draft so
    // this is a distinct gesture, not a repeat of the picker confirmation.
    async fn confirm_draft(&self) {
        self.send("\x05\r").await;
    }

    async fn until(&mut self, s: &str) {
        self.until_clean(s, None).await;
    }

    // A diff can skip unchanged cells in the middle of a status message.
    async fn until_model_row(&mut self, name: &str, provider: &str) {
        self.until_frame(name, |frame| model_row(frame, name, provider))
            .await;
    }

    async fn until_visible(&mut self, s: &str) {
        self.until_frame(s, |frame| frame.contains(s)).await;
    }

    // Tool-specific labels change during a turn; the spinner marks the same
    // activity rule throughout. Don't mistake output containing "Reading" for it.
    fn active_rule(frame: &str) -> bool {
        frame.lines().any(|line| {
            line.strip_prefix("─── ")
                .unwrap_or(line)
                .starts_with(|c: char| ('\u{2800}'..='\u{28ff}').contains(&c))
        })
    }

    async fn until_idle(&mut self, answer: &str) {
        self.until_frame(answer, |frame| {
            frame.contains(answer)
                && !Self::active_rule(frame)
                && !frame.contains("Finishing…")
                && !frame.contains(" Stopping ")
        })
        .await;
    }

    async fn until_frame(&mut self, s: &str, ready: impl Fn(&str) -> bool) {
        timeout(WAIT, async {
            loop {
                self.take_until("\x1b[?2026l").await;
                if ready(&self.parser.screen().contents()) {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "waiting for {s:?} on screen: {:?}",
                self.parser.screen().contents()
            )
        });
    }

    async fn until_clean(&mut self, s: &str, secret: Option<&str>) {
        let bytes = self.take_until(s).await;
        if let Some(secret) = secret {
            assert!(
                !bytes.windows(secret.len()).any(|v| v == secret.as_bytes()),
                "credential echoed"
            );
        }
    }

    async fn take_until(&mut self, s: &str) -> Vec<u8> {
        let out = timeout(WAIT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            loop {
                if let Some(i) = self.buf.windows(s.len()).position(|v| v == s.as_bytes()) {
                    let bytes: Vec<_> = self.buf.drain(..i + s.len()).collect();
                    self.parser.process(&bytes);
                    return bytes;
                }
                let mut buf = [0; 8192];
                match (&self.master).read(&mut buf) {
                    Ok(n) if n > 0 => self.buf.extend_from_slice(&buf[..n]),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        poll.tick().await;
                    }
                    res => panic!("waiting for {s:?}: {res:?}"),
                }
            }
        })
        .await;
        out.unwrap_or_else(|_| {
            panic!(
                "waiting for {s:?}, tail {:?}",
                String::from_utf8_lossy(&self.buf[self.buf.len().saturating_sub(800)..])
            )
        })
    }

    async fn reply_cursor(&mut self) {
        self.until("\x1b[2G\x1b[6n\x1b8").await;
        self.send("\x1b[1;1R\x1b[1;1R\x1b[1;2R").await;
    }

    async fn ready(&mut self) {
        self.reply_cursor().await;
        self.until("\x1b[?25h").await;
    }

    async fn done(&mut self) {
        self.parser.process(&self.buf);
        self.buf.clear();
        let started = std::time::Instant::now();
        let mut read_err: Option<io::Error> = None;
        let status = timeout(WAIT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            let mut buf = [0; 8192];
            loop {
                // Bound each drain so continuous redraws cannot starve the
                // exit check or timeout. Keep the last frame for diagnostics.
                for _ in 0..16 {
                    match (&self.master).read(&mut buf) {
                        Ok(n) if n > 0 => self.parser.process(&buf[..n]),
                        Ok(_) => break,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) => {
                            read_err = Some(err);
                            break;
                        }
                    }
                }
                if let Some(status) = self.child.try_wait().unwrap() {
                    // Drain any final bytes emitted right before exit.
                    for _ in 0..16 {
                        match (&self.master).read(&mut buf) {
                            Ok(n) if n > 0 => self.parser.process(&buf[..n]),
                            _ => break,
                        }
                    }
                    return status;
                }
                poll.tick().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "waiting for Ion to exit after {:?} (read_err={read_err:?}): {:?}",
                started.elapsed(),
                self.parser.screen().contents()
            )
        });
        assert!(
            status.success(),
            "{status} after {:?} (read_err={read_err:?}): {:?}",
            started.elapsed(),
            self.parser.screen().contents()
        );
    }
}

fn route(model: &str, addr: impl std::fmt::Display) -> Route {
    Route::new("local", model, format!("http://{addr}/v1/"))
}

fn save(cli: &Cli, routes: Vec<Route>) -> IonHome {
    let home = IonHome::new(cli.home());
    home.update_config::<_, ConfigError>(|cfg| {
        *cfg = Config::default();
        let mut routes = routes.into_iter();
        if let Some(first) = routes.next() {
            cfg.select_route(first);
        }
        for route in routes {
            cfg.update_route(route);
        }
        Ok(())
    })
    .unwrap();
    home
}

async fn settled(history: &ion_session::SqliteHistory) {
    timeout(WAIT, async {
        let mut poll = tokio::time::interval(Duration::from_millis(5));
        while history.unfinished_turn().unwrap().is_some() {
            poll.tick().await;
        }
    })
    .await
    .unwrap();
}

fn assert_read_only_tools(req: &Value) {
    let mut names = req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["find", "grep", "ls", "read"]);
}

fn model_row(frame: &str, name: &str, provider: &str) -> bool {
    frame.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.any(|word| word == name) && words.next() == Some(provider)
    })
}

fn active(home: &IonHome) -> Route {
    home.load().unwrap().active().unwrap()
}

impl Pty {
    async fn cycle_thinking(&mut self) {
        self.send("\x1b[Z").await;
        self.until_visible("Shift+Tab cycle").await;
        self.send("\x1b[Z").await;
    }

    async fn check_model(&mut self, id: &str) {
        self.send("/session\r").await;
        self.until("Journal:").await;
        self.until(&format!("Model: {id}")).await;
        self.until("\x1b[?2026l").await;
        self.send("\x1b[27u").await;
        self.until("\x1b[?2026l").await;
    }
}

#[tokio::test]
async fn busy_model_switch_leaves_config_unchanged_then_cycles_and_saves_effort() {
    let sock = listen().await;
    let addr = sock.local_addr().unwrap();
    let cli = Cli::new();
    let mut alt = route("second", addr);
    alt.default_effort = Some(Effort::High);
    let home = save(&cli, vec![route("first", addr), alt, route("third", addr)]);
    success(cli.run(&["use", "local", "second"]).await);
    assert_eq!(active(&home).default_effort, Some(Effort::High));
    success(cli.run(&["use", "local", "first"]).await);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("start\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    assert_eq!(read_request(&mut conn).await["model"], "first");
    tty.send("\x04\x10").await;
    tty.until("A turn is active. Press Esc to stop it first.")
        .await;
    assert_eq!(active(&home).model, "first");
    tty.send("\x1b").await;
    tty.until("Turn stopped").await;
    tty.send("kept draft\x10").await;
    tty.until("/second").await;
    tty.send("\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(req["model"], "second");
    assert_eq!(active(&home).model, "first");
    assert_eq!(req["reasoning_effort"], "high");
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "kept draft"
    );
    assert_eq!(
        home.load()
            .unwrap()
            .route("local", "second")
            .unwrap()
            .default_effort,
        Some(Effort::High)
    );
    tty.cycle_thinking().await;
    tty.until_visible("Thinking level: xhigh").await;
    tty.send("\x1b").await;
    tty.until("Turn stopped").await;
    assert_eq!(
        home.load()
            .unwrap()
            .route("local", "second")
            .unwrap()
            .default_effort,
        Some(Effort::High)
    );
    tty.send("/thinking\r").await;
    tty.until_visible("Enter select").await;
    tty.send("\x1b").await;
    tty.until_frame("thinking picker dismissed", |frame| {
        frame.contains("xhigh") && !frame.contains("Enter select")
    })
    .await;
    tty.send("\x10").await;
    tty.until("/third").await;
    tty.send("after switch\r").await;
    let (mut conn, _) = timeout(WAIT, sock.accept()).await.unwrap().unwrap();
    let req = read_request(&mut conn).await;
    assert_eq!(req["model"], "third");
    assert!(req.get("reasoning_effort").is_none(), "{req}");
    tty.send("\x1b").await;
    tty.until("Turn stopped").await;
    tty.send("\x1b[112:80;6u").await;
    tty.check_model("local/second").await;
    tty.send("\x1bp").await;
    tty.check_model("local/first").await;
    tty.send("/quit later\r").await;
    tty.until("/quit takes no arguments").await;
    tty.send("\x03/thinking Low\r").await;
    tty.until_visible("Thinking level: low").await;
    assert_eq!(active(&home).default_effort, None);
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn ambiguous_model_needs_confirmation_but_qualified_id_routes_typeahead() {
    let a = listen().await;
    let b = listen().await;
    let cli = Cli::new();
    let first = route("same", a.local_addr().unwrap());
    let mut second = route("same", b.local_addr().unwrap());
    second.provider = "peer".into();
    let home = save(&cli, vec![first.clone(), second]);
    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("/model same\r").await;
    tty.until_model_row("same", "peer").await;
    assert_eq!(active(&home), first);
    tty.send("\x03/model peer/same\rwhich route?\r").await;
    // Discovery from the cancelled picker may already have contacted either fixture.
    let req = timeout(WAIT, async {
        loop {
            let (mut conn, _) = b.accept().await.unwrap();
            let mut first = [0];
            if conn.peek(&mut first).await.unwrap() == 1 && first[0] == b'P' {
                break read_request(&mut conn).await;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(req["model"], "same");
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        "which route?"
    );
    assert_eq!(active(&home), first);
    tty.send("/quit\r").await;
    tty.done().await;
}

async fn models_request(sock: &TcpListener) -> tokio::net::TcpStream {
    model_list_request(sock, true).await
}

async fn model_list_request(sock: &TcpListener, authenticated: bool) -> tokio::net::TcpStream {
    timeout(WAIT, async {
        let (mut conn, _) = sock.accept().await.unwrap();
        let mut rx = BufReader::new(&mut conn);
        let mut line = String::new();
        rx.read_line(&mut line).await.unwrap();
        assert_eq!(line, "GET /v1/models HTTP/1.1\r\n");
        let mut auth = false;
        loop {
            line.clear();
            assert_ne!(rx.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            auth |= line.eq_ignore_ascii_case("authorization: Bearer fixture-key\r\n");
        }
        assert_eq!(auth, authenticated);
        conn
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn model_discovery_merges_in_place_and_persists_runtime_windows() {
    let sock = listen().await;
    let addr = sock.local_addr().unwrap();
    let cli = Cli::new();
    let mut base = route("qwen-base", addr);
    base.context_window = Some(96_000);
    base.api_key_env = Some("ION_TEST_LIST_KEY".into());
    let mut alt = route("qwen-variant", addr);
    alt.endpoint.pop();
    alt.api_key_env = base.api_key_env.clone();
    alt.default_effort = Some(Effort::High);
    let home = save(&cli, vec![base, alt]);
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--read-only"])
            .env("ION_TEST_LIST_KEY", "fixture-key"),
    );
    tty.ready().await;
    tty.send("\x0c").await;
    let mut conn = models_request(&sock).await;
    tty.until("(loading)").await;
    tty.send("\x1b[27u").await;
    assert_eq!(
        timeout(Duration::from_secs(1), conn.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    tty.send("/model qwen\r").await;
    let mut conn = models_request(&sock).await;
    tty.until_model_row("qwen-variant", "local").await;
    tty.send("\x1b[B").await;
    tty.until("›").await;
    tty.until("\x1b[?2026l").await;
    let body = json!({
        "data": [{"id":"qwen","meta":{"n_ctx":262144,"n_ctx_train":999999}},
                 {"id":"qwen-base","meta":{"n_ctx":12345}}],
        "models": [{"id":"llama-runtime","meta":{"n_ctx":131072}},
                   {"model":"train-only","meta":{"n_ctx_train":8192}}]
    })
    .to_string();
    conn.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tty.until_frame("refresh preserves the highlighted variant", |s| {
        s.contains("(3/3)")
            && s.lines()
                .any(|line| line.contains("›    qwen-variant") && !line.contains("262k"))
            && s.lines()
                .any(|line| model_row(line, "qwen", "local") && line.contains("262k"))
            && !s.contains("262k context")
    })
    .await;
    tty.send("\x1b[H").await;
    tty.until_visible("262k context").await;
    tty.send("\x1b[F").await;
    tty.until_visible("›    qwen-variant").await;
    tty.send("\r").await;
    tty.until("Model: local/qwen-variant").await;
    assert_eq!(active(&home).model, "qwen-base");
    let sock = sock.into_std().unwrap();
    assert_eq!(sock.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    drop(sock);
    for (model, window) in [
        ("train-only", None),
        ("llama-runtime", Some(131_072)),
        ("qwen", Some(262_144)),
    ] {
        tty.send("\x10").await;
        tty.check_model(&format!("local/{model}")).await;
        assert_eq!(
            home.load()
                .unwrap()
                .route("local", model)
                .unwrap()
                .effective_context_window(),
            window
        );
        assert_eq!(active(&home).model, "qwen-base");
    }
    tty.send("/model qwen-base\r").await;
    tty.check_model("local/qwen-base").await;
    assert_eq!(active(&home).context_window, Some(96_000));
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn login_disables_paste_echo_and_restores_it_on_interrupt() {
    use rustix::process::{Pid, Signal, kill_process};

    let cli = Cli::new();
    let mut tty = Pty::open(
        cli.cmd(["login", "openai-codex", "--no-browser"])
            .env("ION_OAUTH_ISSUER", "http://127.0.0.1:1")
            .env("ION_OAUTH_CALLBACK_PORT", "0"),
    );
    tty.until("paste its full callback URL here.").await;
    assert!(
        !tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ECHO)
    );
    kill_process(
        Pid::from_raw(tty.child.id().unwrap().try_into().unwrap()).unwrap(),
        Signal::INT,
    )
    .unwrap();
    let status = timeout(WAIT, tty.child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(130));
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
    assert!(!cli.home().exists());
}

#[tokio::test]
async fn model_search_explains_offline_routes_and_reflects_login() {
    let cli = Cli::new();
    success(cli.run(&["use", "openai-codex", "explicit-codex"]).await);
    success(cli.run(&["use", "openai", "initial"]).await);
    let mut tty = Pty::open(
        cli.cmd(["--no-session", "--read-only"])
            .env("OPENAI_API_KEY", "fixture-key"),
    );
    tty.ready().await;
    tty.send("/model explicit-codex\r").await;
    tty.until("explicit-codex").await;
    tty.until_visible("check /login or /providers").await;
    tty.until("\x1b[?2026l").await;
    tty.send("\x03/model gpt-6.2-sol\r").await;
    tty.until_model_row("gpt-6.2-sol", "openai-codex").await;
    crate::auth::login_device(&cli).await;
    tty.send("\x03/model gpt-6.2-sol\r").await;
    tty.until_frame("the API and subscription routes need disambiguation", |s| {
        model_row(s, "gpt-6.2-sol", "openai-codex") && model_row(s, "gpt-6.2-sol", "openai")
    })
    .await;
    tty.send("\x03/model openai-codex/gpt-6.2-sol\r").await;
    let home = IonHome::new(cli.home());
    tty.until("Model: openai-codex/gpt-6.2-sol").await;
    assert_eq!(active(&home).model, "initial");
    tty.send("\x0cgpt-6.2-sol").await;
    tty.until_frame("ready catalog route above the offline proxy", |s| {
        s.contains("› ✓  gpt-6.2-sol")
            && s.contains("Enter options")
            && model_row(s, "gpt-6.2-sol", "openai-codex")
            && model_row(s, "openai/gpt-6.2-sol", "openrouter")
    })
    .await;
    // No saved effort yet: Enter must stage both options before switching.
    tty.send("\r").await;
    tty.until_visible("Thinking (").await;
    assert_eq!(active(&home).model, "initial");
    tty.send("\x1b[F\r").await;
    tty.until_visible("Speed (").await;
    assert_eq!(active(&home).model, "initial");
    tty.send("\x1b[27u").await;
    tty.until_visible("Thinking (").await;
    tty.send("\r").await;
    tty.until_frame("aligned speed choices", |frame| {
        let column = |name: &str, description: &str| {
            frame
                .lines()
                .find(|line| line.contains(name))?
                .split_once(description)
                .map(|(prefix, _)| prefix.chars().count())
        };
        let normal = column("standard", "normal usage");
        normal.is_some()
            && normal == column("fast ", "increased usage")
            && frame.contains("pin default")
    })
    .await;
    tty.send("\x1b[B\r").await;
    tty.until_visible("Model: openai-codex/gpt-6.2-sol · fast")
        .await;
    assert_eq!(active(&home).model, "initial");
    tty.send("\x0c").await;
    tty.until_visible("› ✓  gpt-6.2-sol").await;
    tty.send("\x13").await;
    tty.until_visible("Default model: openai-codex/gpt-6.2-sol")
        .await;
    assert_eq!(active(&home).default_effort, Some(Effort::Max));
    assert!(active(&home).fast);
    let route = active(&home);
    assert_eq!(route.provider, "openai-codex");
    assert_eq!(route.effective_context_window(), Some(500_000));
    assert_eq!(route.effective_pricing(), None);
    tty.send("6.3-astra").await;
    tty.until_model_row("gpt-6.3-astra", "openai").await;
    tty.send("\x03\x0cgemini").await;
    tty.until_model_row("gemini-4-neon", "google").await;
    tty.send("\x03\x04").await;
    tty.done().await;

    let mut tty = Pty::open(&mut cli.cmd(["--no-session", "--read-only"]));
    tty.ready().await;
    tty.send("\x0c").await;
    // With the saved effort, Enter switches immediately and Right still overrides.
    tty.until_frame("configured model shortcuts", |s| {
        model_row(s, "gpt-6.2-sol", "openai-codex")
            && s.contains("Enter select")
            && s.contains("→ options")
    })
    .await;
    tty.send("\r").await;
    tty.until_visible("Model: openai-codex/gpt-6.2-sol · fast")
        .await;
    assert!(active(&home).fast);
    assert_eq!(active(&home).default_effort, Some(Effort::Max));
    tty.send("\x0c").await;
    tty.until_model_row("gpt-6.2-sol", "openai-codex").await;
    tty.send("\x1b[C").await;
    tty.until_visible("› max").await;
    tty.send("\r").await;
    tty.until_visible("› fast").await;
    tty.send("\x1b[A\r").await;
    tty.until_visible("Model: openai-codex/gpt-6.2-sol").await;
    assert!(!active(&home).fast);
    tty.send("/speed\r").await;
    tty.until_visible("› standard").await;
    tty.send("\x1b[B\x13").await;
    tty.until_frame("saved speed is not the active tier", |s| {
        s.contains("Default speed saved")
            && s.lines().any(|l| l.contains("standard") && l.contains('✓'))
    })
    .await;
    assert!(active(&home).fast);
    tty.send("\x1b[27u/speed\r").await;
    tty.until_visible("› standard").await;
    tty.send("\r").await;
    tty.until_visible("Model: openai-codex/gpt-6.2-sol").await;
    assert!(active(&home).fast);
    assert_eq!(active(&home).default_effort, Some(Effort::Max));
    tty.send("\x04").await;
    tty.done().await;
}

#[tokio::test]
async fn ctrl_z_restores_the_tty_until_continued_and_preserves_the_draft() {
    use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};

    let cli = Cli::new();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    for fullscreen in [false, true] {
        let mut cmd = cli.cmd(["--no-session", "--read-only"]);
        if fullscreen {
            cmd.arg("--fullscreen");
        }
        let mut tty = Pty::open(cmd.process_group(0));
        let pid = Pid::from_raw(tty.child.id().unwrap() as i32).unwrap();
        tty.ready().await;
        tty.send("retained-draft").await;
        tty.until("retained-draft").await;
        tty.send("\x1a").await;
        timeout(WAIT, async {
            loop {
                match waitpid(Some(pid), WaitOptions::UNTRACED | WaitOptions::NOHANG).unwrap() {
                    Some((_, status))
                        if status.stopping_signal() == Some(Signal::TSTP.as_raw()) =>
                    {
                        break;
                    }
                    None => tokio::time::sleep(Duration::from_millis(5)).await,
                    other => panic!("unexpected child state: {other:?}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
        kill_process(pid, Signal::CONT).unwrap();
        tty.reply_cursor().await;
        if fullscreen {
            tty.until("\x1b[?1049h").await;
        }
        tty.until("retained-draft").await;
        assert_ne!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
        tty.send("\x15\x04").await;
        tty.done().await;
    }
}

#[tokio::test]
async fn editor_sigint_cancels_only_the_edit_and_reaps_the_child() {
    use rustix::process::{Pid, Signal, kill_process_group};

    let cli = Cli::new();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    let editor = cli.path().join("interrupt.sh");
    let path = cli.path().join("edit-path");
    fs::write(&editor, "#!/bin/sh\nprintf '%s' \"$1\" > \"$EDIT_PATH\"\nprintf 'partial edit' > \"$1\"\nprintf 'EDITOR_READY\\n'\nread -r line\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let mut tty = Pty::sized(
        cli.cmd(["--no-session", "--read-only"])
            .process_group(0)
            .env("VISUAL", editor)
            .env("TMPDIR", cli.path())
            .env("EDIT_PATH", &path),
        None,
        160,
        30,
    );
    tty.ready().await;
    tty.send("original draft\x07").await;
    tty.until("EDITOR_READY").await;
    assert!(
        tcgetattr(&tty.slave)
            .unwrap()
            .local_modes
            .contains(LocalModes::ISIG)
    );
    let draft = PathBuf::from(fs::read_to_string(path).unwrap());
    assert!(draft.exists());
    kill_process_group(
        Pid::from_raw(tty.child.id().unwrap().try_into().unwrap()).unwrap(),
        Signal::INT,
    )
    .unwrap();
    tty.reply_cursor().await;
    tty.until_frame("cancelled edit with recovery path", |frame| {
        frame.contains("original draft")
            && frame.contains("Editor cancelled; draft unchanged")
            && frame.contains(draft.to_str().unwrap())
    })
    .await;
    assert_eq!(fs::read_to_string(&draft).unwrap(), "partial edit");
    tty.send("\x15/quit\r").await;
    tty.done().await;
    assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, tty.saved);
}

#[tokio::test]
async fn external_editor_gets_cooked_tty_and_private_file_then_undo_restores_draft() {
    let cli = Cli::new();
    save(&cli, vec![route("first", "127.0.0.1:1")]);
    let editor = cli.path().join("fixture.sh");
    fs::write(&editor, "#!/bin/sh\nset -eu\n[ \"$(find \"$1\" -perm 600 -print)\" = \"$1\" ]\n[ \"$(cat \"$1\")\" = old-draft ]\nprintf 'EDITOR_READY\\n'\nread -r text\nprintf '%s' \"$text\" > \"$1\"\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    for fullscreen in [false, true] {
        let mut cmd = cli.cmd(["--no-session", "--read-only"]);
        cmd.env("VISUAL", &editor).env("EDITOR", "/invalid");
        if fullscreen {
            cmd.arg("--fullscreen");
        }
        let mut tty = Pty::open(&mut cmd);
        let saved = tty.saved;
        tty.ready().await;
        tty.send("old-draft\x07").await;
        tty.until("EDITOR_READY").await;
        assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, saved);
        tty.send("new-draft\n").await;
        tty.until("new-draft\r\n").await;
        if fullscreen {
            tty.until("\x1b[?1049h").await;
        }
        tty.until("new-draft").await;
        assert_ne!(tcgetattr(&tty.slave).unwrap().local_modes, saved);
        tty.send("\x1f").await;
        tty.until("old").await;
        tty.send("\x15\x04").await;
        tty.done().await;
        assert_eq!(tcgetattr(&tty.slave).unwrap().local_modes, saved);
    }
}
