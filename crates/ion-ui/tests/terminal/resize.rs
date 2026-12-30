use super::*;

// Scrollback-preservation matrix across terminal resize.

pub(super) async fn fixture(dir: &std::path::Path) {
    use serde_json::json;
    std::fs::write(dir.join("seed.txt"), "seed-data\n").unwrap();
    std::fs::write(dir.join("edit.txt"), "old-value\n").unwrap();
    std::fs::write(
        dir.join("stream.sh"),
        "echo pipe-head\nwhile [ -f stream.sh ] && [ ! -f release ] && (( SECONDS < 20 )); do sleep 0.05; done\necho pipe-tail\n",
    )
    .unwrap();
    let call = |id: &str, name: &str, args| ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
        replay: None,
    };
    let batch = |parts| Response {
        parts,
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    };
    let text = |s: &str| Response {
        parts: vec![ContentPart::Text(s.into())],
        stop: StopReason::EndTurn,
        usage: None,
        response_id: None,
    };
    let provider = Arc::new(ScriptedProvider::new([
        batch(vec![
            call("seed", "read", json!({"path":"seed.txt"})),
            call("inspect", "read", json!({"path":"edit.txt"})),
        ]),
        text("Seed prose here.\n\n```rs\nlet seed = 42;\n```"),
        batch(vec![call(
            "fix",
            "edit",
            json!({"path":"edit.txt", "edits":[{"old_text":"old-value", "new_text":"new-value"}]}),
        )]),
        batch(vec![call(
            "pipe",
            "bash",
            json!({"command":"bash stream.sh", "timeout_secs":25}),
        )]),
        text("Stream settled"),
        text("Queue settled"),
    ]));
    let runtime = Runtime::builder(
        provider,
        ModelRef {
            provider: ProviderId("offline".into()),
            model: ModelId("workload".into()),
        },
    )
    .cwd(dir)
    .tools(ion_harness::tools())
    .build()
    .unwrap();
    let session = runtime.open_or_create(dir.join("work.db")).await.unwrap();
    run_terminal_with_mode(&session, Mode::Inline)
        .await
        .unwrap();
    session.close().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("edit.txt")).unwrap(),
        "new-value\n"
    );
    println!("ION_FIXTURE_OK");
}

#[test]
fn resize_workload_100_42_22_80() {
    let mut pty = Pty::at_height("workload", 30);
    pty.parser = vt100::Parser::new(30, 100, 512);
    pty.parser
        .process(format!("SHELL-SEED{}", "\r\n".repeat(30)).as_bytes());
    pty.wait_visible("workload");
    pty.send("seed-run\r");
    pty.wait_visible("let seed = 42;");
    // vt100 crops the bottom on shrink. Model displacement by the dock's
    // reflow before set_size; the published lines themselves fit at 42.
    shrink_primary(&mut pty.parser, 42, 24);
    pty.resize(42, 24);
    pty.send("stream-run\r");
    pty.wait_visible("pipe-head");
    pty.send("steer-now\rnext-run\x1b[13;3u");
    pty.wait_visible("Steer: steer-now");
    assert!(
        pty.parser
            .screen()
            .contents()
            .contains("Alt+↑ restore unsent")
    );
    pty.send("\x1b[200~draft-one\ndraft-two\nlast-end\x1b[201~\x1b[D\x1b[D\x1b[D!");
    pty.wait_visible("last-!end");
    check_workload(&mut pty);
    pty.send("\x1bc");
    pty.wait_visible("Recorded edits");
    pty.send("\r");
    pty.wait_visible("History · Esc back");
    pty.resize(22, 18);
    let history = pty.parser.screen().contents();
    assert!(
        history.contains("old-value") && history.contains("new-value"),
        "{history}"
    );
    assert!(!history.contains("draft-one"));
    pty.send("\x1b[102;6useed-run");
    pty.wait_visible("1/1");
    pty.send("\x1b[27u\x1b[27u");
    pty.wait_visible("last-!end");
    pty.resize(80, 28);
    check_workload(&mut pty);
    std::fs::write(pty.home.path().join("release"), "").unwrap();
    pty.wait_visible("Queue settled");
    pty.send("? ");
    pty.wait_visible("last-!? end");
    pty.send("\x03/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

fn shrink_primary(parser: &mut vt100::Parser, cols: u16, rows: u16) {
    let s = parser.screen();
    let (height, width) = s.size();
    let (y, x) = s.cursor_position();
    let mut displaced = height - rows;
    let mut caret = y;
    for (i, row) in s.rows(0, width).enumerate() {
        let cells = ion_tui::layout::width(&row, width) as u16;
        let extra = cells.saturating_sub(1) / cols;
        displaced += extra;
        if i < usize::from(y) {
            caret += extra;
        }
    }
    parser
        .process(format!("\x1b[{displaced}S\x1b[{};{}H", caret + 1 - displaced, x + 1).as_bytes());
}

fn check_workload(pty: &mut Pty) {
    let screen = pty.parser.screen();
    let (y, x) = screen.cursor_position();
    let mut lines = screen.rows(0, screen.size().1).collect::<Vec<_>>();
    assert_eq!(
        (x, lines[usize::from(y)].trim()),
        (7, "last-!end"),
        "{lines:?}"
    );
    lines.extend(scrollback(pty));
    let text = lines.join("\n");
    for token in [
        "SHELL-SEED",
        "seed-run",
        "2 reads",
        "Seed prose",
        "let seed = 42;",
        "stream-run",
        "Edit edit.txt",
        "pipe-head",
        "steer-now",
        "next-run",
        "draft-one",
        "draft-two",
        "last-!end",
    ] {
        assert_eq!(text.matches(token).count(), 1, "{token}: {text}");
    }
}

#[test]
fn narrow_inspection_preserves_draft_and_evidence() {
    let mut pty = Pty::open("shipping");
    // Seed primary scrollback before Ion's first frame. vt100 crops rather
    // than reflows primary rows, so check short prefixes, not wrapped tails.
    pty.parser = vt100::Parser::new(24, 100, 512);
    pty.parser
        .process(format!("SHELL-SEED{}", "\r\n".repeat(24)).as_bytes());
    pty.wait_visible("shipping");
    pty.send(&format!("{}\r", shipping::PROMPT));
    pty.wait_visible(shipping::REPLY);
    // Put the caret inside the last line, not at the end of the paste.
    pty.send("\x1b[200~DRAFT-ONE\nDRAFT-TWO\nLASTend\x1b[201~\x1b[D\x1b[D\x1b[D-");
    pty.wait_visible("LAST-end");
    check_primary(&mut pty);

    pty.send("\x1be");
    pty.wait_visible("Command history");
    pty.send("\r");
    pty.wait_visible("pricing: checked subtotal 0001 USD");
    pty.send("\x1b[6~");
    pty.wait_visible("pricing: checked subtotal 0023 USD");
    inspect_sizes(&mut pty, |frame| {
        assert!(frame.starts_with("Output 1/4"), "{frame}");
        assert!(frame.contains("Esc back"), "{frame}");
        let body = frame.lines().skip(1).collect::<String>();
        assert!(
            body.starts_with("pricing: checked subtotal 0023 USD"),
            "{frame}"
        );
        assert!(
            body.trim_start_matches("pricing: checked subtotal 0023 USD")
                .trim_start()
                .starts_with("pricing: checked subtotal 0024 USD"),
            "{frame}"
        );
        assert_eq!(body.matches("0023 USD").count(), 1, "{frame}");
        assert!(!body.contains("0022 USD"), "{frame}");
    });
    // A match near EOF is shown with preceding context. That context
    // wraps on narrow screens and must not push the match out of view.
    pty.resize(80, 24);
    assert!(
        pty.parser
            .screen()
            .contents()
            .contains("pricing: checked subtotal 0023 USD")
    );
    pty.send("\x1b[102;6u1800");
    pty.wait_visible("1800 USD");
    inspect_sizes(&mut pty, |frame| {
        assert!(
            frame.lines().collect::<String>().contains("1800 USD"),
            "{frame}"
        );
        assert!(frame.contains("1/1"), "{frame}");
    });
    pty.send("\x1b[27u\x1b[27u");
    pty.wait_visible("History · Esc back");
    assert!(pty.parser.screen().contents().contains("Bash"));
    return_and_disclose(&mut pty);

    pty.send("\x1bc");
    let enter = pty.wait_visible("Recorded edits and writes");
    assert_one_presentation(&enter, "\x1b[24M", "Recorded edits");
    pty.send("\r");
    pty.wait_visible("History · Esc back");
    inspect_sizes(&mut pty, |frame| {
        assert!(frame.starts_with("History · Esc back"), "{frame}");
        assert_eq!(frame.matches("Edit shipping.sh").count(), 1, "{frame}");
        // Strip continuation rails only; both sides of the hunk must survive.
        let text = frame
            .lines()
            .map(|line| line.trim_end().trim_start_matches("   │ "))
            .collect::<String>();
        assert!(
            text.contains(
                "-    if (( $1 > free_threshold )); then+    if (( $1 >= free_threshold )); then"
            ),
            "{frame}"
        );
    });
    return_and_disclose(&mut pty);
    pty.send("!");
    pty.wait_visible("LAST-!end");
    pty.send("\x03/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

fn inspect_sizes(pty: &mut Pty, check: impl Fn(&str)) {
    for (w, h) in [(26, 18), (80, 24), (32, 28)] {
        pty.resize(w, h);
        // resize stops at the first completed paint for this geometry.
        let s = pty.parser.screen();
        assert!(s.alternate_screen() && s.hide_cursor());
        let frame = s.contents();
        assert!(
            !frame.contains("DRAFT-") && !frame.contains("LAST-end"),
            "{frame}"
        );
        check(&frame);
    }
}

fn return_and_disclose(pty: &mut Pty) {
    pty.send("\x1b[27u");
    let leave = pty.wait_visible("LAST-end");
    assert_one_presentation(&leave, "\x1b[?1049l", "LAST-end");
    check_primary(pty);
    pty.send("\x0f");
    pty.wait_visible("Tool output expanded");
    check_primary(pty);
    pty.resize(100, 24);
    assert!(
        pty.parser
            .screen()
            .contents()
            .contains("Tool output expanded")
    );
    check_primary(pty);
    pty.send("\x0f");
    pty.wait_visible("Tool output collapsed");
    check_primary(pty);
}

fn check_primary(pty: &mut Pty) {
    let s = pty.parser.screen();
    assert!(!s.alternate_screen() && !s.hide_cursor());
    let (y, x) = s.cursor_position();
    let (_, w) = s.size();
    let lines = s.rows(0, w).collect::<Vec<_>>();
    assert_eq!(x, 6);
    assert_eq!(lines[usize::from(y)].trim_end(), " LAST-end");
    assert_eq!(lines[usize::from(y) - 1].trim_end(), " DRAFT-TWO");
    assert_eq!(lines[usize::from(y) - 2].trim_end(), " DRAFT-ONE");

    let mut rows = lines;
    rows.extend(scrollback(pty));
    for marker in [
        "SHELL-SEED",
        "Run bash check",
        "× Bash bash",
        "Read check.log",
        "Read shipping.sh",
        "Edit shipping.sh",
        "• Bash bash",
        "Fixed the free",
        "DRAFT-ONE",
        "DRAFT-TWO",
        "LAST-end",
    ] {
        assert_eq!(
            rows.iter().filter(|line| line.contains(marker)).count(),
            1,
            "{marker}: {rows:?}"
        );
    }
}

// Walk the primary grid one row at a time without overlapping snapshots.
fn scrollback(pty: &mut Pty) -> Vec<String> {
    let mut rows = Vec::new();
    for offset in 1.. {
        pty.parser.screen_mut().set_scrollback(offset);
        let s = pty.parser.screen();
        if s.scrollback() != offset {
            break;
        }
        rows.push(s.rows(0, s.size().1).next().unwrap());
    }
    pty.parser.screen_mut().set_scrollback(0);
    rows
}

fn check_resize(out: &str, height: u16, marker: &str) {
    untouched(out);
    assert_one_presentation(out, &format!("\x1b[{height}M"), marker);
}

fn assert_one_presentation(out: &str, transition: &str, marker: &str) {
    let (_, after) = out
        .split_once(transition)
        .unwrap_or_else(|| panic!("{out:?}"));
    let (body, _) = after.split_once(END_SYNC).unwrap();
    assert!(body.contains(marker), "{out:?}");
}

const SEED: &str = "WRAPHEAD";
const SEED_TAIL: &str = "WRAPTAIL";

fn untouched(out: &str) {
    assert!(!out.contains("\x1b[?1049"));
    assert!(!out.contains(SEED) && !out.contains(SEED_TAIL) && !out.contains("SEEDWRAP"));
    assert!(!out.contains("\x1b[2J") && !out.contains("\x1b[3J"));
}

#[test]
fn capped_stream_resizes_without_publishing_the_preview_or_draft() {
    let mut pty = Pty::open("resize");
    pty.parser = vt100::Parser::new(24, 100, 512);
    pty.parser
        .process(format!("SHELL-SEED{}", "\r\n".repeat(24)).as_bytes());
    pty.wait_visible("fixture");
    pty.send("SEEDWRAP\r");
    pty.wait_visible(SEED_TAIL);
    pty.send("GATEBURST\r");
    pty.wait_visible("BATCH-0");
    pty.send("KEEPDRAFT");
    pty.wait_visible("KEEPDRAFT");
    for (w, h, next) in [
        (48, 17, Some("BATCH-1")),
        (120, 36, Some("BATCH-2")),
        (32, 12, Some("Preview limited")),
        (100, 24, None),
    ] {
        let out = pty.resize(w, h);
        if h == 12 {
            // The entire 36-row viewport's dock was below the crop.
            untouched(&out);
            assert_one_presentation(&out, "\x1b[12;1H\r\n", "KEEPDRAFT");
        } else {
            check_resize(&out, h, "KEEPDRAFT");
        }
        if let Some(marker) = next {
            pty.signal("-USR2");
            untouched(&pty.wait_visible(marker));
        }
        let frame = pty.parser.screen().contents();
        assert!(frame.contains(next.unwrap_or("Preview limited")), "{frame}");
        assert_eq!(frame.matches("KEEPDRAFT").count(), 1, "{frame}");
    }
    pty.send("\x1b[27u");
    pty.wait_visible("Turn stopped");
    let frame = pty.parser.screen().contents();
    assert!(frame.contains("KEEPDRAFT"), "{frame}");
    assert!(!frame.contains("Preview limited"), "{frame}");
    let history = scrollback(&mut pty).join("\n");
    assert_eq!(history.matches("SHELL-SEED").count(), 1, "{history}");
    assert_eq!(
        history.matches(SEED).count() + frame.matches(SEED).count(),
        1,
        "{history}\n{frame}"
    );
    for marker in ["KEEPDRAFT", "long streamed", "Preview limited"] {
        assert!(!history.contains(marker), "{history}");
    }
    pty.send("\x15/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}

#[test]
fn resize_matrix_keeps_native_scrollback_draft_and_live_tail() {
    let mut pty = Pty::open("resize");
    pty.wait_for("ion\x1b[0m");

    // Commit a wrapped and an unwrapped row into native scrollback, then
    // park an unsent draft.
    pty.send("SEEDWRAP\r");
    let out = pty.wait_for(SEED_TAIL);
    assert!(out.contains(SEED));
    pty.send("KEEPDRAFT");
    pty.wait_for("KEEPDRAFT");

    // Width shrink: the dock repositions, scrollback rows stay untouched.
    check_resize(&pty.resize(60, 24), 24, "KEEPDRAFT");

    // Width grow: same guarantee.
    check_resize(&pty.resize(100, 24), 24, "KEEPDRAFT");

    // Disclosure never switches buffers or reprints unrelated prompts.
    pty.send("\x0f");
    untouched(&pty.wait_for("Tool output expanded"));
    check_resize(&pty.resize(64, 20), 20, "KEEPDRAFT");
    pty.send("\x0f");
    pty.wait_visible("Tool output collapsed");

    // Streaming with compact tools: resize mid-turn, then release the gate.
    // Ctrl-U drops the parked draft so the prompt itself carries the gate.
    pty.send("\x15GATE\r");
    pty.wait_for("HEAD-LIVE");
    pty.send("MIDRAFT");
    pty.wait_for("MIDRAFT");
    check_resize(&pty.resize(44, 24), 24, "MIDRAFT");
    pty.signal("-USR2");
    pty.wait_for("TAIL-LIVE");
    pty.signal("-USR2");
    let out = pty.wait_for("STREAMFULL");
    untouched(&out);

    // Streaming with expanded tools: resize while expanded, collapse,
    // then release the gate; the turn still settles.
    pty.send("\x15GATE2\r");
    pty.wait_for("HEAD-LIVE");
    pty.send("\x0f");
    untouched(&pty.wait_for("Tool output expanded"));
    check_resize(&pty.resize(48, 22), 22, "HEAD-LIVE");
    pty.send("\x0f");
    pty.wait_visible("Tool output collapsed");
    pty.send("KEPT2");
    let out = pty.wait_for("KEPT2");
    assert!(!out.contains(SEED) && !out.contains(SEED_TAIL));
    pty.signal("-USR2");
    pty.wait_for("TAIL-LIVE");
    pty.signal("-USR2");
    let out = pty.wait_for("STREAMFULL");
    untouched(&out);

    pty.send("\x15/quit\r");
    pty.wait_for("ION_FIXTURE_OK");
    pty.finish();
}
