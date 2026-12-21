use super::*;

// Scrollback-preservation matrix across terminal resize.

#[test]
fn narrow_inspection_preserves_draft_and_evidence() {
    let home = tempfile::tempdir().unwrap();
    let mut pty = Pty::open_in("shipping", Some(home.path()));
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
    pty.wait_visible("pricing: checked subtotal 0023 USD");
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
    pty.wait_visible("Recorded edits and writes");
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
        // Inspect the first synchronized paint, not merely a later recovery.
        pty.wait_for("\x1b[?2026l");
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
    pty.wait_visible("LAST-end");
    check_primary(pty);
    pty.send("\x0f");
    pty.wait_visible("Tool output expanded");
    check_primary(pty);
    pty.resize(100, 24);
    // Inline resize clears the old dock before painting its replacement.
    pty.wait_visible("Tool output expanded");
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
        pty.resize(w, h);
        untouched(&pty.wait_for("\x1b[J"));
        untouched(&pty.wait_visible("KEEPDRAFT"));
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
    pty.resize(60, 24);
    untouched(&pty.wait_for("\x1b[J"));
    untouched(&pty.wait_for("KEEPDRAFT"));

    // Width grow: same guarantee.
    pty.resize(100, 24);
    untouched(&pty.wait_for("\x1b[J"));
    untouched(&pty.wait_for("KEEPDRAFT"));

    // Disclosure never switches buffers or reprints unrelated prompts.
    pty.send("\x0f");
    untouched(&pty.wait_for("Tool output expanded"));
    pty.resize(64, 20);
    untouched(&pty.wait_for("KEEPDRAFT"));
    pty.send("\x0f");
    pty.wait_visible("Tool output collapsed");

    // Streaming with compact tools: resize mid-turn, then release the gate.
    // Ctrl-U drops the parked draft so the prompt itself carries the gate.
    pty.send("\x15GATE\r");
    pty.wait_for("HEAD-LIVE");
    pty.send("MIDRAFT");
    pty.wait_for("MIDRAFT");
    pty.resize(44, 24);
    untouched(&pty.wait_for("\x1b[J"));
    let out = pty.wait_for("\x1b[?25h");
    untouched(&out);
    assert!(out.contains("MIDRAFT"));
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
    pty.resize(48, 22);
    untouched(&pty.wait_for("HEAD-LIVE"));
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
