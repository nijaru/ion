use ion_agent::Notice;
use ion_session::{Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus, TurnId};

use super::*;
use crate::{Decoder, Mode};

fn keys(app: &mut TuiApp, bytes: &[u8]) {
    let mut dec = Decoder::default();
    let mut events = dec.feed(bytes);
    for event in dec.expire_escape() {
        events.push(event);
    }
    app.input(&mut events.into()).unwrap();
}

fn tool(app: &mut TuiApp, seq: u64, name: &str, output: String) {
    app.notice(Notice::Committed(Record {
        seq: Seq(seq),
        entry: Entry::ToolResult {
            evidence: if name == "web_fetch" {
                ion_session::ToolEvidence::summary("819 bytes".into())
            } else {
                Default::default()
            },
            turn: TurnId(1),
            occ: OccurrenceId {
                seq: Seq(0),
                idx: 0,
            },
            call_id: seq.to_string(),
            tool: name.into(),
            status: ToolStatus::Ok,
            model_view: output,
            artifact: None,
            scratch: None,
            compact: None,
            images: Vec::new(),
        },
    }))
    .unwrap();
}

#[test]
fn command_picker_anchors_the_painted_result_without_replacing_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.set_mode(Mode::Fullscreen);
    tool(&mut app, 1, "bash", "earlier log".into());
    tool(&mut app, 2, "bash", "latest log".into());
    keys(&mut app, b"my draft\x1be");
    keys(&mut app, b"earlier");
    keys(&mut app, b"\r");
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "earlier");
    assert!(
        menu.picker
            .selected()
            .unwrap()
            .label
            .contains("earlier log")
    );
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    keys(&mut app, b"\r");
    assert_eq!(app.ui.mode, Mode::Viewer);
    assert!(
        matches!(app.session.viewport.anchor(), Some(crate::view::Anchor::Item { id, .. }) if id.seq == Seq(1))
    );
    assert!(app.session.log.is_none());
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Fullscreen);
    assert!(app.session.viewport.follow_tail());
    assert_eq!(app.ui.composer.text(), "my draft");
    assert_eq!(app.next_action(), None);
}

fn pointer(app: &mut TuiApp, kind: crate::Pointer, x: u16, y: u16) {
    app.step(crate::TermEvent::Pointer { kind, x, y }, None)
        .unwrap();
}

fn present(app: &mut TuiApp) -> crate::ShadowDiff<Vec<u8>> {
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    assert!(out.shadow().is_some());
    out
}

#[test]
fn transcript_drag_highlights_and_copies_whole_glyphs_on_release() {
    use crate::Pointer::*;
    let (_dir, _, records) = text_session(&["a界e\u{301}z".into()]);
    for mode in [Mode::Viewer, Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 16);
        for rec in &records {
            app.notice(Notice::Committed(rec.clone())).unwrap();
        }
        app.set_mode(mode);
        let layout = app.dock_layout();
        let mut out = present(&mut app);
        let frame = out.shadow().unwrap();
        let i = frame.cells().iter().position(|c| c.ch == '界').unwrap();
        let (x, y) = ((i % 80) as u16, (i / 80) as u16);
        pointer(&mut app, Down, x + 2, y);
        pointer(&mut app, Drag, x + 1, y);
        assert!(
            app.frame(&layout).cells()[i..i + 3]
                .iter()
                .all(|c| c.style.reverse)
        );
        assert!(app.session.copy.is_none());
        pointer(&mut app, Up, x + 1, y);
        assert_eq!(app.session.copy.as_deref(), Some("界e\u{301}"));
        assert!(app.session.copy_notice.unwrap().contains("requested"));
        app.render(std::time::Instant::now(), &mut out).unwrap();
        assert!(String::from_utf8_lossy(&out.into_inner()).contains("\x1b]52;"));
    }
}

#[test]
fn transcript_drag_across_one_wide_glyph_is_not_a_click() {
    use crate::Pointer::*;
    let (_dir, _, records) = text_session(&["界".into()]);
    let mut app = TuiApp::new(80, 16);
    for rec in records {
        app.notice(Notice::Committed(rec)).unwrap();
    }
    app.set_mode(Mode::Viewer);
    let layout = app.dock_layout();
    let out = present(&mut app);
    let frame = out.shadow().unwrap();
    let i = frame.cells().iter().position(|c| c.ch == '界').unwrap();
    let (x, y) = ((i % 80) as u16, (i / 80) as u16);
    for (a, b) in [(x, x + 1), (x + 1, x)] {
        pointer(&mut app, Down, a, y);
        pointer(&mut app, Drag, b, y);
        assert!(
            app.frame(&layout).cells()[i..i + 2]
                .iter()
                .all(|c| c.style.reverse)
        );
        pointer(&mut app, Up, b, y);
        assert_eq!(app.session.copy.take().as_deref(), Some("界"));
    }
}

#[test]
fn transcript_drag_rejoins_soft_wraps_but_keeps_hard_breaks() {
    let text = "@https://example.org/abcdefghijklmnopqrstuvwxyz  next word\nlast!";
    assert_drag_copy(text, 24, text);
}

#[test]
fn transcript_drag_keeps_tab_spacing_at_a_soft_wrap() {
    let text = "@abcdefghijklmnop\t!";
    // Two margins and the prompt rail leave 19, 20, or 36 content cells.
    assert_drag_copy(text, 23, "@abcdefghijklmnop  !");
    assert_drag_copy(text, 24, "@abcdefghijklmnop   !");
    assert_drag_copy(text, 40, "@abcdefghijklmnop   !");
}

fn assert_drag_copy(text: &str, w: u16, expected: &str) {
    use crate::Pointer::*;
    let (_dir, _, records) = text_session(&[text.into()]);
    for mode in [Mode::Viewer, Mode::Fullscreen] {
        let mut app = TuiApp::new(w, 22);
        for rec in &records {
            app.notice(Notice::Committed(rec.clone())).unwrap();
        }
        app.set_mode(mode);
        let out = present(&mut app);
        let frame = out.shadow().unwrap();
        for (kind, ch) in [(Down, '@'), (Drag, '!'), (Up, '!')] {
            let i = frame.cells().iter().position(|c| c.ch == ch).unwrap();
            pointer(
                &mut app,
                kind,
                (i % usize::from(w)) as u16,
                (i / usize::from(w)) as u16,
            );
        }
        assert_eq!(app.session.copy.as_deref(), Some(expected));
    }
}

#[test]
fn log_drag_across_one_wide_glyph_is_not_a_click() {
    use crate::Pointer::*;
    let mut app = TuiApp::new(80, 8);
    capture(&mut app, 5);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"o");
    let log = app.session.log.as_mut().unwrap();
    log.loaded(&log.request().unwrap().clone(), Ok("A界B".into()));
    let mut frame = crate::Frame::new(80, 8);
    log.paint(&mut frame);
    for (a, b) in [(1, 2), (2, 1), (1, 1)] {
        log.pointer(Down, a, 1, frame.size());
        log.pointer(Drag, b, 1, frame.size());
        let mut painted = crate::Frame::new(80, 8);
        log.paint(&mut painted);
        assert!(
            painted.cells()[81..83]
                .iter()
                .all(|c| c.style.reverse == (a != b))
        );
        log.pointer(Up, b, 1, frame.size());
        assert_eq!(log.take_copy().as_deref(), (a != b).then_some("界"));
    }
}

#[test]
fn transcript_drag_ignores_inline_header_clicks_and_resize() {
    use crate::Pointer::*;
    let mut app = TuiApp::new(80, 12);
    tool(&mut app, 1, "read", "hello".into());
    pointer(&mut app, Down, 0, 1);
    assert!(app.session.drag.is_none());
    app.set_mode(Mode::Viewer);
    pointer(&mut app, Down, 0, 1);
    assert!(app.session.drag.is_none());
    let _out = present(&mut app);
    pointer(&mut app, Down, 0, 0);
    assert!(app.session.drag.is_none());
    pointer(&mut app, Down, 0, 1);
    pointer(&mut app, Up, 0, 1);
    assert!(app.session.copy.is_none());
    pointer(&mut app, Down, 0, 1);
    assert!(app.session.drag.is_some());
    app.step(crate::TermEvent::Resize(60, 10), None).unwrap();
    pointer(&mut app, Up, 10, 2);
    assert!(app.session.copy.is_none());
}

#[test]
fn transcript_drag_rejects_oversized_selections() {
    use crate::Pointer::*;
    let (_dir, _, records) = text_session(&["x".repeat(80000)]);
    let mut app = TuiApp::new(512, 256);
    for rec in records {
        app.notice(Notice::Committed(rec)).unwrap();
    }
    app.set_mode(Mode::Viewer);
    let _out = present(&mut app);
    pointer(&mut app, Down, 0, 1);
    pointer(&mut app, Up, 511, 255);
    assert!(app.session.copy.is_none());
    assert!(app.session.copy_notice.unwrap().contains("64 KiB"));
}

#[test]
fn blocked_replacement_never_supplies_unseen_transcript_or_log_cells() {
    use crate::Pointer::*;
    use std::{cell::Cell, io, time::Instant};
    struct Gate<'a>(&'a Cell<bool>);
    impl io::Write for Gate<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.get() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let text = format!("AAAA\nBBBB\n{}", "rest\n".repeat(20));
    let (_dir, _, records) = text_session(std::slice::from_ref(&text));
    for log in [false, true] {
        let mut app = TuiApp::new(40, 8);
        if log {
            capture(&mut app, text.len() as u64);
            app.set_mode(Mode::Viewer);
            keys(&mut app, b"o");
            let output = app.session.log.as_mut().unwrap();
            output.loaded(&output.request().unwrap().clone(), Ok(text.clone()));
        } else {
            for rec in &records {
                app.notice(Notice::Committed(rec.clone())).unwrap();
            }
            app.set_mode(Mode::Viewer);
            keys(&mut app, b"\x1b[1;5H");
        }
        let blocked = Cell::new(false);
        let mut out = crate::ShadowDiff::new(Gate(&blocked));
        app.render(Instant::now(), &mut out).unwrap();
        let i = out
            .shadow()
            .unwrap()
            .cells()
            .windows(4)
            .position(|r| r.iter().all(|c| c.ch == 'A'))
            .unwrap();
        let (x, y) = ((i % 40) as u16, (i / 40) as u16);
        keys(&mut app, b"\x1b[B");
        blocked.set(true);
        app.render(Instant::now(), &mut out).unwrap();
        assert!(out.writing_frame());
        assert_eq!(out.shadow().unwrap().cells()[i].ch, 'A');
        for expected in [None, Some("BBBB")] {
            pointer(&mut app, Down, x, y);
            pointer(&mut app, Drag, x + 3, y);
            pointer(&mut app, Up, x + 3, y);
            let copy = if log {
                app.session.log.as_mut().unwrap().take_copy()
            } else {
                app.session.copy.take()
            };
            assert_eq!(copy.as_deref(), expected);
            blocked.set(false);
            app.render(Instant::now(), &mut out).unwrap();
            assert_eq!(out.shadow().unwrap().cells()[i].ch, 'B');
        }
    }
}

#[test]
fn history_copy_follows_visible_prompt_and_reply() {
    let (_dir, _, records) = text_session(&["**prompt**".into()]);
    let mut app = TuiApp::new(80, 12);
    for rec in records {
        app.notice(Notice::Committed(rec)).unwrap();
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"y");
    assert_eq!(app.session.copy.take().as_deref(), Some("**prompt**"));
    assert!(
        app.session
            .search
            .as_ref()
            .unwrap()
            .header(80)
            .contains("Clipboard copy requested")
    );
    app.resize(80, 2);
    keys(&mut app, b"y");
    assert_eq!(app.session.copy.take().as_deref(), Some("ok"));
    keys(&mut app, b"\x1b");
    assert_eq!(app.ui.mode, Mode::Inline);
}

#[test]
fn history_copy_declines_empty_and_oversized_items() {
    let mut app = TuiApp::new(80, 6);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"y");
    assert!(app.session.copy.is_none());
    assert!(
        app.session
            .search
            .as_ref()
            .unwrap()
            .header(80)
            .contains("No text")
    );
    let (_dir, _, records) = text_session(&["x".repeat(crate::screen::CLIPBOARD_LIMIT + 1)]);
    for rec in records {
        app.notice(Notice::Committed(rec)).unwrap();
    }
    keys(&mut app, b"\x1b[1;5Hy");
    assert!(app.session.copy.is_none());
    assert!(
        app.session
            .search
            .as_ref()
            .unwrap()
            .header(80)
            .contains("64 KiB")
    );
}

#[test]
fn history_copy_uses_tool_preview_and_y_still_types_in_find() {
    let mut app = TuiApp::new(80, 6);
    tool(&mut app, 1, "bash", "one\ntwo".into());
    app.session.replay_through = Seq(2);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"y");
    assert!(app.session.copy.is_none());
    app.session.replay_through = Seq(1);
    keys(&mut app, b"y");
    assert_eq!(app.session.copy.take().as_deref(), Some("one\ntwo"));
    keys(&mut app, b"\x1b[102;6uy");
    assert_eq!(app.session.search.as_ref().unwrap().query, "y");
    assert!(app.session.copy.is_none());
}

fn highlighted(app: &mut TuiApp) -> String {
    let layout = app.dock_layout();
    highlighted_text(&app.frame(&layout))
}

fn highlighted_text(frame: &crate::Frame) -> String {
    frame
        .cells()
        .iter()
        .filter(|c| c.style.reverse)
        .map(|c| c.ch)
        .collect()
}

#[test]
fn history_search_jumps_between_expanded_diff_and_tool_rows() {
    let mut app = TuiApp::new(80, 7);
    tool(
        &mut app,
        1,
        "edit",
        "@@ -0,0 +1,10 @@\n".to_owned() + &"+ordinary\n".repeat(9) + "+NeEdLe in diff",
    );
    tool(
        &mut app,
        2,
        "bash",
        "NEEDLE in output\na\nb\nc\nd\ne\nf\ng\n".into(),
    );
    assert_eq!(app.session.active, Some(TurnId(1)));

    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle\x14");
    assert!(!app.ui.thinking);
    assert!(app.session.actions.is_empty());
    assert_eq!(app.mode(), Mode::Viewer);
    finish_previews(&mut app);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let header: String = frame.cells()[..80].iter().map(|c| c.ch).collect();
    assert!(header.starts_with("Search: needle_ · 1/2 · Enter/Shift+Enter · Esc close"));
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));
    keys(&mut app, b"\r");
    assert!(highlighted(&mut app).contains("NEEDLE in output"));
    keys(&mut app, b"\x07");
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));
    keys(&mut app, b"\x1b[13;2u");
    assert!(highlighted(&mut app).contains("NEEDLE in output"));
    keys(&mut app, b"\x1b[103;6u");
    assert!(highlighted(&mut app).contains("+NeEdLe in diff"));

    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Viewer);
    assert!(highlighted(&mut app).is_empty());

    keys(&mut app, b"\x1b[102;6ucancel\x1b");
    assert!(app.session.search.is_none());
    assert_eq!(app.mode(), Mode::Viewer);
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Inline);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.session.active, Some(TurnId(1)));
}

#[test]
fn history_find_starts_at_viewport_and_preserves_batched_navigation() {
    let mut app = TuiApp::new(64, 5);
    for seq in 1..=3 {
        tool(
            &mut app,
            seq,
            "bash",
            format!("needle {seq}\n{}", "tail\n".repeat(8)),
        );
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[1;5H\x1b[102;6uneedle\r");
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("needle 2"));
    keys(&mut app, b"\x1b[27u\x1b[102;6uneedle\x04");
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("needle 2"));
    assert_eq!(app.mode(), Mode::Viewer);
    assert!(app.next_action().is_none());
}

#[test]
fn inspecting_a_diff_does_not_move_the_fullscreen_transcript() {
    let mut app = TuiApp::new(88, 28);
    app.set_mode(Mode::Fullscreen);
    tool(
        &mut app,
        1,
        "edit",
        (0..100).map(|i| format!("+changed line {i}\n")).collect(),
    );
    for i in 2..40 {
        tool(&mut app, i, "bash", format!("result {i}"));
    }
    keys(&mut app, b"keep this draft");
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uchanged line 42");
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("changed line 42"));
    app.resize(48, 17);
    tool(&mut app, 40, "bash", "new output".into());
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Viewer);
    keys(&mut app, b"\x1b");
    assert!(app.session.viewport.follow_tail());
    keys(&mut app, b"\x1b[5~");
    let parked = app.session.viewport.anchor().unwrap();
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[1;5F");
    assert!(app.session.viewport.follow_tail());
    keys(&mut app, b"\x1b");
    assert_eq!(app.session.viewport.anchor(), Some(parked));
    assert_eq!(app.ui.composer.text(), "keep this draft");
}

#[test]
fn expansion_keeps_the_composer_and_live_preferences_in_both_layouts() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        tool(
            &mut app,
            1,
            "bash",
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine".into(),
        );
        keys(&mut app, b"draft\x0f [ok] yro");
        assert_eq!(app.mode(), mode);
        assert_eq!(app.ui.composer.text(), "draft [ok] yro");
        assert!(app.expanded());
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let text: String = frame.cells().iter().map(|c| c.ch).collect();
        assert!(text.contains("draft [ok] yro"));
        if mode == Mode::Inline {
            let mut out = crate::ShadowDiff::new(Vec::new());
            for _ in 0..4 {
                app.render(std::time::Instant::now(), &mut out).unwrap();
            }
            let bytes = String::from_utf8(out.into_inner()).unwrap();
            assert!(bytes.contains("eight") && !bytes.contains("\x1b[?1049"));
        } else {
            assert!(text.contains("eight"));
        }
        assert!(!text.contains("History ·"));
        keys(&mut app, b"\x14");
        assert!(app.ui.thinking && app.expanded());
        assert!(matches!(
            app.next_action(),
            Some(crate::Action::SaveUiPrefs(_))
        ));
        keys(&mut app, b"\x0f!");
        assert!(!app.expanded());
        assert_eq!(app.mode(), mode);
        assert_eq!(app.ui.composer.text(), "draft [ok] yro!");
        assert!(app.ui.thinking);
    }
}

#[test]
fn expanding_and_switching_layouts_keep_web_content_in_history() {
    let mut app = TuiApp::new(64, 20);
    tool(
        &mut app,
        1,
        "web_fetch",
        format!(
            "Source: https://example.org/\nFinal URL: https://example.org/\nUntrusted web content · offset=0\n{}[11]: foreword.html",
            "page text\n".repeat(80)
        ),
    );
    keys(&mut app, b"draft\x0f");
    let mut out = crate::ShadowDiff::new(Vec::new());
    for _ in 0..3 {
        app.render(std::time::Instant::now(), &mut out).unwrap();
    }
    let inline = String::from_utf8(out.into_inner()).unwrap();
    assert!(
        inline.contains("819 bytes") && !inline.contains("foreword"),
        "{inline}"
    );
    keys(&mut app, b"\x1b[21~");
    assert_eq!(app.mode(), Mode::Fullscreen);
    let full = screen(&mut app);
    assert!(
        full.contains("819 bytes") && !full.contains("foreword"),
        "{full}"
    );
    keys(&mut app, b"\x1b[102;6uforeword");
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("foreword"));
    keys(&mut app, b"\x1b");
    assert!(app.expanded());
    assert!(!screen(&mut app).contains("foreword"));
    assert_eq!(app.ui.composer.text(), "draft");
}

#[test]
fn fullscreen_find_uses_the_pi_chord_and_returns_to_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.set_mode(Mode::Fullscreen);
    keys(&mut app, b"/draft");
    assert!(app.session.search.is_none());
    keys(&mut app, b"\x1b[102;6u/ny");
    assert_eq!(app.session.search.as_ref().unwrap().query, "/ny");
    keys(&mut app, b"\x1b");
    assert_eq!(app.mode(), Mode::Fullscreen);
    assert_eq!(app.composer().text(), "/draft");
    assert!(app.next_action().is_none());
}

#[test]
fn wrapped_phrase_jumps_to_its_starting_row() {
    let mut app = TuiApp::new(24, 5);
    tool(
        &mut app,
        1,
        "bash",
        "before\n0123456789 Alpha BETA gamma\nafter".into(),
    );
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6ualpha beta");
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.len(), 1);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let top: String = frame.cells()[24..48].iter().map(|c| c.ch).collect();
    assert!(top.contains("0123456789 Alpha"), "{top:?}");
    assert!(highlighted(&mut app).contains("Alpha"));
}

#[test]
fn narrow_search_header_keeps_query_before_count_and_hints() {
    let query = "a very long search phrase";
    let mut app = TuiApp::new(24, 8);
    tool(&mut app, 1, "bash", query.into());
    tool(&mut app, 2, "bash", query.into());
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[1;5H\x1b[102;6ua very long search phrase");
    finish_previews(&mut app);
    for (w, tail, escape) in [(10, "…rase", false), (16, "…phrase", true)] {
        app.resize(w, 8);
        finish_previews(&mut app);
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let header: String = frame.cells()[..usize::from(w)]
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(header.starts_with(&format!("?{tail} 1/2")), "{header:?}");
        assert_eq!(header.trim_end().ends_with("Esc"), escape, "{header:?}");
    }
}

#[test]
fn first_stream_frame_highlights_the_match_after_the_separator() {
    let mut app = TuiApp::new(80, 8);
    tool(&mut app, 1, "bash", "previous output".into());
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    let mut out = crate::ShadowDiff::new(Vec::new());
    let now = Instant::now();
    app.render(now, &mut out).unwrap();
    app.notice(Notice::Live {
        rev: Seq(1),
        turn: Some(TurnId(1)),
        tail: LiveTail {
            text: "first line wraps when the window narrows  \nneedle here  \nneedle next".into(),
            ..Default::default()
        }
        .into(),
    })
    .unwrap();
    assert_eq!(
        app.render(now, &mut out).unwrap(),
        Some(crate::Paint::Stream)
    );
    assert_eq!(highlighted_text(out.shadow().unwrap()), "needle here");

    keys(&mut app, b"\r");
    assert!(app.render(now, &mut out).unwrap().is_some());
    assert_eq!(highlighted_text(out.shadow().unwrap()), "needle next");

    // After reflow the first match occupies the second match's old row.
    app.step(crate::TermEvent::Resize(26, 8), None).unwrap();
    assert!(app.render(now, &mut out).unwrap().is_some());
    assert_eq!(highlighted_text(out.shadow().unwrap()), "needle next");
}

#[test]
fn live_search_deltas_keep_committed_matches_and_update_live_highlights() {
    let mut app = TuiApp::new(80, 8);
    tool(&mut app, 1, "bash", "needle in history".into());
    for seq in 2..=520 {
        tool(&mut app, seq, "bash", "ordinary output".into());
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle\r");
    finish_previews(&mut app);
    assert_eq!(app.session.search.as_ref().unwrap().len(), 1);
    for (text, n) in [("partial nee", 0), ("partial needle", 1), ("replaced", 0)] {
        app.notice(Notice::Live {
            rev: Seq(520),
            turn: Some(TurnId(1)),
            tail: LiveTail {
                text: text.into(),
                ..LiveTail::default()
            }
            .into(),
        })
        .unwrap();
        app.update_live(crate::Paint::Stream);
        let _ = highlighted(&mut app);
        assert_eq!(app.session.search.as_ref().unwrap().len(), 1 + n);
        if n != 0 {
            keys(&mut app, b"\r");
            assert_eq!(highlighted(&mut app), "partial needle");
        } else {
            assert!(highlighted(&mut app).contains("needle in history"));
        }
    }
    tool(&mut app, 521, "bash", "another needle".into());
    app.update_search();
    assert_eq!(app.session.search.as_ref().unwrap().len(), 2);
    keys(&mut app, b"\r");
    assert!(highlighted(&mut app).contains("another needle"));
}

#[test]
fn a_committed_result_releases_a_vanished_tool_search_anchor() {
    let mut app = TuiApp::new(48, 8);
    let turn = TurnId(1);
    app.activate(turn);
    app.live(
        turn,
        Seq(0),
        LiveTail {
            active_tools: vec![ion_session::ActiveTool {
                occ: Some(OccurrenceId {
                    seq: Seq(0),
                    idx: 0,
                }),
                output: "transient progress".into(),
                ..ion_session::ActiveTool::new("bash: build")
            }],
            ..Default::default()
        },
    );
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6utransient");
    let mut out = crate::ShadowDiff::new(Vec::new());
    let now = Instant::now();
    app.render(now, &mut out).unwrap();
    assert!(highlighted_text(out.shadow().unwrap()).contains("transient progress"));

    tool(&mut app, 1, "bash", "done".into());
    app.render(now, &mut out).unwrap();
    assert!(app.session.search.as_ref().unwrap().hit().is_none());

    app.live(
        turn,
        Seq(1),
        LiveTail {
            text: format!("{}final answer", "more text\n".repeat(20)),
            ..Default::default()
        },
    );
    app.render(now + Duration::from_millis(20), &mut out)
        .unwrap();
    let screen: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
    assert!(screen.contains("final answer"), "{screen}");
    assert!(app.session.viewport.follow_tail());
}

#[test]
fn stopping_a_stream_keeps_the_remaining_search_hit_in_view() {
    let mut app = TuiApp::new(80, 8);
    tool(&mut app, 1, "bash", "needle in history".into());
    tool(&mut app, 2, "bash", "ordinary output\n".repeat(20));
    let turn = TurnId(1);
    app.notice(Notice::Live {
        rev: Seq(2),
        turn: Some(turn),
        tail: LiveTail {
            text: "partial needle".into(),
            ..LiveTail::default()
        }
        .into(),
    })
    .unwrap();
    app.update_live(crate::Paint::Stream);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    assert_eq!(highlighted(&mut app), "partial needle");

    app.notice(Notice::Committed(Record {
        seq: Seq(3),
        entry: Entry::TurnEnded {
            turn,
            outcome: ion_session::TurnOutcome::Stopped,
            wall_ms: ion_session::WallMs(1),
        },
    }))
    .unwrap();
    assert!(highlighted(&mut app).contains("needle in history"));
    assert_eq!(app.session.search.as_ref().unwrap().len(), 1);
}

fn capture(app: &mut TuiApp, bytes: u64) {
    use ion_session::{ArtifactId, ArtifactRef};
    let id = ArtifactId("capture".into());
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::ToolResult {
            evidence: Default::default(),
            turn: TurnId(1),
            occ: OccurrenceId {
                seq: Seq(0),
                idx: 0,
            },
            call_id: "call".into(),
            tool: "bash".into(),
            status: ToolStatus::Ok,
            model_view: "ordinary output".into(),
            artifact: Some(ArtifactRef {
                id,
                bytes,
                sha256: [0; 32],
                complete: true,
            }),
            scratch: None,
            compact: None,
            images: Vec::new(),
        },
    }))
    .unwrap();
}

fn screen(app: &mut TuiApp) -> String {
    let layout = app.dock_layout();
    app.frame(&layout).cells().iter().map(|c| c.ch).collect()
}

#[test]
fn both_find_bars_reject_bad_pastes_without_searching_a_prefix() {
    for log in [false, true] {
        let mut app = TuiApp::new(80, 8);
        capture(&mut app, 6);
        app.set_mode(Mode::Viewer);
        if log {
            keys(&mut app, b"o");
        }
        keys(&mut app, b"\x1b[102;6uold");
        for text in ["a\tb".into(), "a\nb".into(), "é".repeat(511)] {
            app.step(crate::TermEvent::Paste(text), None).unwrap();
            assert!(screen(&mut app).contains("Search unchanged"));
        }
        app.step(crate::TermEvent::PasteTooLarge, None).unwrap();
        assert!(screen(&mut app).contains("Search unchanged · paste discarded"));
        app.step(crate::TermEvent::Paste("new".into()), None)
            .unwrap();
        assert!(screen(&mut app).contains("Search: oldnew_"));
    }
}

#[test]
fn pasted_log_search_replaces_copy_feedback() {
    use crate::Pointer::*;
    let mut app = TuiApp::new(80, 8);
    capture(&mut app, 6);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"o\x1b[102;6u");
    let log = app.session.log.as_mut().unwrap();
    log.loaded(&log.request().unwrap().clone(), Ok("needle".into()));
    log.paint(&mut crate::Frame::new(80, 8));
    for (kind, x) in [(Down, 0), (Drag, 5), (Up, 5)] {
        log.pointer(kind, x, 1, (80, 8));
    }
    assert_eq!(log.take_copy().as_deref(), Some("needle"));
    assert!(screen(&mut app).contains("Clipboard copy requested"));
    app.step(crate::TermEvent::Paste("needle".into()), None)
        .unwrap();
    assert!(screen(&mut app).contains("Search: needle_"));
}

#[test]
fn history_and_output_keep_focus_over_a_busy_draft() {
    let mut app = TuiApp::new(80, 8);
    capture(&mut app, 2 * log::PAGE + 1);
    keys(&mut app, b"parked");
    app.activate(TurnId(2));
    app.set_mode(Mode::Viewer);
    let header = screen(&mut app);
    assert!(
        header.contains("History · Esc back · y copy · o output · r revise · Ctrl+Shift+F find")
    );
    keys(&mut app, b"r");
    assert!(screen(&mut app).contains("Scroll to an edit or write"));
    keys(&mut app, b"y");
    assert_eq!(app.session.copy.take().as_deref(), Some("ordinary output"));
    keys(&mut app, b"o");
    let output = screen(&mut app);
    assert!(output.contains("Output 1/3"));
    assert!(output.contains("Esc back · Ctrl+Shift+F find · Drag to copy · Left/Right blocks"));
    keys(&mut app, b"yor\x1b[C");
    assert!(screen(&mut app).contains("Output 2/3"));
    keys(&mut app, b"\x1b[1;5F");
    assert!(screen(&mut app).contains("Output 3/3"));
    keys(&mut app, b"\x1b[D");
    assert!(screen(&mut app).contains("Output 2/3"));
    keys(&mut app, b"\x1b[1;5H\x1b[102;6uyor");
    assert!(screen(&mut app).contains("Search: yor_"));
    keys(&mut app, b"\x03");
    app.resize(24, 3);
    let output = screen(&mut app);
    assert!(output.contains("Output 1/3"));
    assert!(output.ends_with("Esc back · Drag to copy "), "{output:?}");
    keys(&mut app, b"\x1b");
    assert!(screen(&mut app).starts_with("History · Esc back      "));
    keys(&mut app, b"\x1b[102;6uyor");
    assert!(screen(&mut app).contains("yor"));
    keys(&mut app, b"\x1b");
    assert_eq!(app.ui.mode, Mode::Viewer);
    keys(&mut app, b"\x0f");
    assert_eq!(app.ui.mode, Mode::Inline);
    assert_eq!(app.ui.composer.text(), "parked");
    assert!(app.session.copy.is_none());
    assert!(app.session.actions.is_empty());
    assert!(app.busy());
}

#[tokio::test]
async fn output_find_moves_only_the_selected_span_on_one_line() {
    let mut app = TuiApp::new(32, 5);
    let text = "go NOW or now!";
    capture(&mut app, text.len() as u64);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"o\x1b[102;6unow");
    let log = app.session.log.as_mut().unwrap();
    log.loaded(&log.request().unwrap().clone(), Ok(text.into()));
    tokio::time::sleep(std::time::Duration::from_millis(81)).await;
    let req = log.find_request().unwrap();
    log.found(&req, req.scan(async |_| Ok(text.into())).await);
    for expected in [3..6, 10..13] {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        for (x, cell) in frame.cells()[32..64].iter().enumerate() {
            assert_eq!(cell.style.reverse, expected.contains(&x), "column {x}");
        }
        keys(&mut app, b"\r");
    }
}

#[test]
fn output_end_tracks_reflow_until_manual_scroll() {
    let mut app = TuiApp::new(80, 10);
    let text = format!(
        "{}final verdict",
        "a line that wraps in a narrow terminal\n".repeat(40)
    );
    capture(&mut app, text.len() as u64);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"o");
    let log = app.session.log.as_mut().unwrap();
    log.loaded(&log.request().unwrap().clone(), Ok(text));
    keys(&mut app, b"\x1b[1;5F");
    assert!(screen(&mut app).contains("final verdict"));
    app.resize(24, 6);
    assert!(screen(&mut app).contains("final verdict"));
    keys(&mut app, b"\x1b[5~");
    assert!(!screen(&mut app).contains("final verdict"));
}

#[test]
fn output_and_history_return_one_view_at_a_time() {
    for back in [b"\x03", b"\x0f"] {
        let mut app = TuiApp::new(80, 8);
        capture(&mut app, 16);
        app.set_mode(Mode::Fullscreen);
        keys(&mut app, b"draft");
        app.set_mode(Mode::Viewer);
        keys(&mut app, b"o\x1b[102;6uquery");
        keys(&mut app, back);
        if back == b"\x03" {
            assert!(screen(&mut app).contains("Output 1/1"));
            keys(&mut app, back);
        }
        assert!(screen(&mut app).starts_with("History ·"));
        keys(&mut app, b"\x1b[102;6uquery");
        keys(&mut app, back);
        assert_eq!(app.ui.mode, Mode::Fullscreen);
        assert_eq!(app.ui.composer.text(), "draft");
        assert!(!app.session.expanded);
        assert!(app.session.actions.is_empty());
    }
}

#[test]
fn help_renders_history_and_output_actions() {
    for (filter, expected) in [
        ("top item", "History: y · Copy top item"),
        ("revision if", "History: r · Draft a revision"),
        ("capture block", "Output: Right · Next capture block"),
        (
            "previous match",
            "Find: Shift+Enter / Ctrl+Shift+G · Previous match",
        ),
    ] {
        let mut app = TuiApp::new(96, 16);
        keys(&mut app, b"/help\r");
        keys(&mut app, filter.as_bytes());
        let frame = screen(&mut app);
        assert!(frame.contains(expected), "{frame}");
    }
}

#[test]
fn history_search_refreshes_when_an_artifact_arrives() {
    let mut app = TuiApp::new(80, 8);
    capture(&mut app, 16);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle\r");
    assert_eq!(app.session.search.as_ref().unwrap().len(), 0);

    app.session.viewport.artifact_loaded(
        app.session.transcript.items()[0].id,
        Some(crate::view::artifact::Preview {
            text: "needle in capture".into(),
            tail: None,
            clipped: false,
        }),
    );
    app.update_search();
    assert_eq!(app.session.search.as_ref().unwrap().len(), 1);
    keys(&mut app, b"\r");
    assert!(highlighted(&mut app).contains("needle in capture"));
}

#[test]
fn search_does_not_cross_paragraphs_hard_breaks_or_live_parts() {
    use ion_ai::{ContentPart, Message, Role, StopReason};
    use ion_session::AttemptId;

    let mut app = TuiApp::new(24, 9);
    let turn = TurnId(1);
    app.ui.thinking = true;
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::AssistantCommitted {
            facts: vec![],
            turn,
            attempt: AttemptId(1),
            input_rev: Seq(0),
            msg: Message {
                role: Role::Assistant,
                parts: vec![ContentPart::Text("alpha\n\nbeta  \ngamma".into())],
            },
            stop: StopReason::EndTurn,
            usage: None,
            response_id: None,
        },
    }))
    .unwrap();
    app.notice(Notice::Live {
        rev: Seq(1),
        turn: Some(turn),
        tail: LiveTail {
            reasoning: "delta".into(),
            text: "epsilon".into(),
            ..Default::default()
        }
        .into(),
    })
    .unwrap();
    app.update_live(crate::Paint::Stream);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6u");
    for (keys_with_query, hits) in [
        (b"\x15alpha beta\r".as_slice(), 0),
        (b"\x15beta gamma\r", 0),
        (b"\x15delta epsilon\r", 0),
        (b"\x15delta\r", 1),
        (b"\x15epsilon\r", 1),
    ] {
        keys(&mut app, keys_with_query);
        app.update_search();
        assert_eq!(
            app.session.search.as_ref().unwrap().len(),
            hits,
            "{keys_with_query:?}"
        );
    }
}

#[test]
fn full_content_search_needs_a_snapshot_and_dedupes_preview_hits() {
    use ion_ai::{ContentPart, Message, ModelId, ModelRef, ProviderId, Role};
    use ion_session::{
        Authority, Event, Journal, SessionId, SqliteHistory, SqliteJournal, TurnMachine, WallMs,
    };

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("find".into())).unwrap();
    let ev = Event::Submit {
        key: None,
        input: Message {
            role: Role::User,
            parts: vec![ContentPart::Text("alpha beta needle".into())],
        },
        authority: Authority::new(
            ModelRef {
                provider: ProviderId("p".into()),
                model: ModelId("m".into()),
            },
            Vec::new(),
            [0; 32],
        ),
        wall_ms: WallMs(1),
    };
    let plan = TurnMachine::step(&db.head().unwrap(), None, ev)
        .unwrap()
        .into_plan()
        .unwrap();
    db.commit(plan).unwrap();
    let records = SqliteHistory::open(&path)
        .unwrap()
        .page(Seq(0), 16)
        .unwrap();
    let binding = db.history_binding().unwrap();
    drop(db);

    // Without a detached snapshot, full-content search stays disabled.
    let mut app = TuiApp::new(80, 8);
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle\r");
    app.update_search();
    assert_eq!(app.session.search.as_ref().unwrap().len(), 0);

    // With the snapshot, a match already found in previewed rows counts once.
    let mut app = TuiApp::new(80, 8);
    app.session.history = Some(Reader::new(binding));
    for rec in &records {
        app.notice(Notice::Committed(rec.clone())).unwrap();
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    finish_previews(&mut app);
    wait_page(&mut app);
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.len(), 1);
    assert!(search.hit().is_some());
    assert!(search.full.as_ref().unwrap().finished());
}

/// Commits one user+assistant turn per text and returns the binding plus
/// every record in journal order. The large user texts force the
/// full-content scan across more than one budgeted page.
fn text_session(
    texts: &[String],
) -> (
    tempfile::TempDir,
    ion_session::sqlite::HistoryBinding,
    Vec<Record>,
) {
    use ion_session::{SessionId, SqliteHistory, SqliteJournal};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("find".into())).unwrap();
    append(&mut db, 1, texts, "ok");
    let records = SqliteHistory::open(&path)
        .unwrap()
        .page(Seq(0), 64)
        .unwrap();
    (temp, db.history_binding().unwrap(), records)
}

fn append(db: &mut ion_session::SqliteJournal, first: u64, texts: &[String], reply: &str) {
    use ion_ai::{ContentPart, Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason};
    use ion_session::{Authority, Effect, Event, Journal, TurnId, TurnMachine, WallMs};

    let authority = Authority::new(
        ModelRef {
            provider: ProviderId("p".into()),
            model: ModelId("m".into()),
        },
        Vec::new(),
        [0; 32],
    );
    for (i, text) in texts.iter().enumerate() {
        let turn = TurnId(i as u64 + first);
        let started = TurnMachine::step(
            &db.head().unwrap(),
            None,
            Event::Submit {
                key: None,
                input: Message {
                    role: Role::User,
                    parts: vec![ContentPart::Text(text.clone())],
                },
                authority: authority.clone(),
                wall_ms: WallMs(1),
            },
        )
        .unwrap();
        let ion_session::Committed::Applied(started) = started.commit(db).unwrap() else {
            panic!("expected fresh admission")
        };
        let Some(Effect::CallModel { attempt, .. }) = started.effect else {
            panic!("expected a model dispatch");
        };
        let done = TurnMachine::step(
            &db.head().unwrap(),
            None,
            Event::ModelDone {
                turn,
                attempt,
                resp: Response {
                    parts: vec![ContentPart::Text(reply.into())],
                    stop: StopReason::EndTurn,
                    usage: None,
                    response_id: None,
                },
                rejected: Vec::new(),
                wall_ms: WallMs(2),
            },
        )
        .unwrap();
        db.commit(done.into_plan().unwrap()).unwrap();
    }
}

fn finish_previews(app: &mut TuiApp) {
    for _ in 0..=app.session.transcript.items().len() {
        app.update_search();
        if !app.session.search.as_ref().unwrap().preview_pending {
            return;
        }
    }
    panic!("preview scan stalled");
}

fn wait_page(app: &mut TuiApp) {
    app.session
        .search
        .as_mut()
        .unwrap()
        .full
        .as_mut()
        .unwrap()
        .pending()
        .unwrap()
        .wait();
}

#[test]
fn find_opens_the_bound_reader_only_on_the_first_page_and_can_retry() {
    let (_temp, binding, _) = text_session(&["needle".into()]);
    let mut reader = Reader::new(binding.clone());
    let moved = binding.path().with_extension("moved");
    std::fs::rename(binding.path(), &moved).unwrap();
    let mut first = reader.request("needle", Seq(0), Seq(1)).unwrap();
    first.wait();
    assert!(matches!(first.result, Some(None)));
    std::fs::rename(moved, binding.path()).unwrap();
    let mut retry = reader.request("needle", Seq(0), Seq(1)).unwrap();
    retry.wait();
    assert!(matches!(retry.result, Some(Some(_))));
}

#[test]
fn failed_history_page_keeps_preview_hits_and_retries_on_query_edit() {
    let (_temp, binding, records) = text_session(&["needle".into()]);
    let mut app = TuiApp::new(80, 8);
    app.session.history = Some(Reader::new(binding.clone()));
    for rec in records {
        app.notice(Notice::Committed(rec)).unwrap();
    }
    // Break only the detached scan, after the preview has been projected.
    let db = rusqlite::Connection::open(binding.path()).unwrap();
    db.execute_batch("ALTER TABLE entries RENAME TO unavailable")
        .unwrap();
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    finish_previews(&mut app);
    wait_page(&mut app);
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert!(search.hit().is_some());
    assert!(
        search.header(80).contains("incomplete"),
        "{}",
        search.header(80)
    );
    assert!(search.header(16).contains('!'));
    db.execute_batch("ALTER TABLE unavailable RENAME TO entries")
        .unwrap();
    keys(&mut app, b"\x7f");
    finish_previews(&mut app);
    wait_page(&mut app);
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert!(!search.header(80).contains("incomplete"));
    assert!(search.hit().is_some());
}

#[test]
fn idle_scheduler_finishes_pages_and_resumes_after_append() {
    use crate::ShadowDiff;
    use ion_session::SqliteJournal;

    let mut texts = vec![filler(""); 5];
    texts.push("needle".into());
    let (_temp, binding, records) = text_session(&texts);
    let history = binding.open().unwrap();
    let mut app = TuiApp::new(80, 8);
    app.session.history = Some(Reader::new(binding.clone()));
    let mut out = ShadowDiff::new(Vec::new());
    let now = Instant::now();
    // Model a clipped preview at each journal position so only the
    // detached scan can find either marker.
    for rec in records {
        tool(&mut app, rec.seq.0, "bash", "preview".into());
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    for expected in 1..=2 {
        let before = app.session.transcript.rev();
        if expected == 2 {
            let mut db = SqliteJournal::open_existing(binding.path()).unwrap();
            append(&mut db, 7, &["another needle".into()], "ok");
            for rec in history.page(before, 64).unwrap() {
                tool(&mut app, rec.seq.0, "bash", "preview".into());
            }
        }
        assert!(app.render(now, &mut out).unwrap().is_some());
        let search = app.session.search.as_ref().unwrap();
        if expected == 1 {
            assert!(search.preview_pending);
            assert!(search.next <= 16);
            assert!(
                app.search_ready(),
                "another preview batch needs no I/O or timer"
            );
        } else {
            assert_eq!(search.full.as_ref().unwrap().cursor, before);
        }
        let mut pages = 0;
        for _ in 0..64 {
            let search = app.session.search.as_ref().unwrap();
            // An append can take multiple preview frames. Until they finish,
            // the full scan's done flag still refers to the previous revision.
            if !search.preview_pending
                && let Some(full) = &search.full
            {
                if full.finished() {
                    break;
                }
                wait_page(&mut app);
                pages += 1;
            }
            assert!(app.render(now, &mut out).unwrap().is_some());
        }
        let search = app.session.search.as_ref().unwrap();
        assert_eq!(pages, if expected == 1 { 2 } else { 1 });
        assert_eq!(search.full_hits().len(), expected);
        assert!(search.full.as_ref().unwrap().finished());
        assert!(app.session.viewport.is_at_hit());
        assert!(!app.search_ready());
        assert!(app.render(now, &mut out).unwrap().is_none());
    }
}

fn filler(marker: &str) -> String {
    let mut text = String::new();
    if !marker.is_empty() {
        text.push_str(marker);
        text.push('\n');
    }
    for _ in 0..5000 {
        text.push_str("filler line\n");
    }
    text
}

#[test]
fn initial_find_prefers_the_visible_stream_when_a_raw_match_arrives_together() {
    use ion_session::{SessionId, SqliteHistory, SqliteJournal};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("find".into())).unwrap();
    append(&mut db, 1, &["first".into()], "old needle**bold**");
    append(&mut db, 2, &["next".into()], "done");
    let mut app = TuiApp::new(80, 8);
    app.session.history = Some(Reader::new(db.history_binding().unwrap()));
    for rec in SqliteHistory::open(&path)
        .unwrap()
        .page(Seq(0), 64)
        .unwrap()
    {
        if matches!(
            rec.entry,
            Entry::AssistantCommitted {
                turn: TurnId(2),
                ..
            }
        ) {
            break;
        }
        app.notice(Notice::Committed(rec)).unwrap();
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle**");
    finish_previews(&mut app);
    wait_page(&mut app);
    app.notice(Notice::Live {
        rev: app.session.transcript.rev(),
        turn: Some(TurnId(2)),
        tail: LiveTail {
            text: "streaming needle** here".into(),
            ..LiveTail::default()
        }
        .into(),
    })
    .unwrap();
    app.update_live(crate::Paint::Stream);
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.full_hits().len(), 1);
    assert_eq!(search.live.len(), 1);
    assert!(search.hit().unwrap().item().is_none());
    keys(&mut app, b"\r");
    assert!(
        app.session
            .search
            .as_ref()
            .unwrap()
            .hit()
            .unwrap()
            .item()
            .is_some()
    );
}

#[test]
fn live_hit_counts_once_and_stays_selected_when_its_item_commits() {
    let mut app = TuiApp::new(80, 8);
    tool(&mut app, 1, "bash", "needle in history".into());
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    app.update_search();
    assert_eq!(app.session.search.as_ref().unwrap().len(), 1);

    // The streaming tail holds the only other match; select it.
    app.notice(Notice::Live {
        rev: Seq(1),
        turn: Some(TurnId(1)),
        tail: LiveTail {
            text: "streaming needle here".into(),
            ..LiveTail::default()
        }
        .into(),
    })
    .unwrap();
    app.update_live(crate::Paint::Stream);
    app.update_search();
    keys(&mut app, b"\r");
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.len(), 2);
    assert_eq!(search.selected, 1);
    assert!(search.hit().is_some_and(|hit| hit.item().is_none()));

    // The live text commits as its own item: the hit must not duplicate.
    app.notice(Notice::Committed(Record {
        seq: Seq(2),
        entry: Entry::AssistantCommitted {
            facts: vec![],
            turn: TurnId(1),
            attempt: ion_session::AttemptId(1),
            input_rev: Seq(0),
            msg: ion_ai::Message {
                role: ion_ai::Role::Assistant,
                parts: vec![ion_ai::ContentPart::Text("streaming needle here".into())],
            },
            stop: ion_ai::StopReason::EndTurn,
            usage: None,
            response_id: None,
        },
    }))
    .unwrap();
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.committed.len(), 2);
    assert!(search.live.is_empty());
    assert_eq!(
        search.len(),
        2,
        "the committed item must not duplicate its live hit"
    );
    assert_eq!(search.selected, 1);
    assert_eq!(
        search.hit().and_then(Hit::item),
        Some(app.session.transcript.items()[1].id)
    );
    assert!(search.header(80).contains("2/2"));
}

#[test]
fn resize_preserves_the_selected_match_within_one_tool_result() {
    let mut app = TuiApp::new(80, 8);
    tool(
        &mut app,
        1,
        "bash",
        concat!(
            "needle one\nthis line wraps when the terminal narrows\nneedle two\n",
            "0123456789abcdefg needle three      needle extra\nneedle four",
        )
        .into(),
    );
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[1;5H\x1b[102;6uneedle\r");
    // The third match changes row start. The fourth changes ordinal because
    // the two matches on the preceding line split into separate rows.
    for expected in ["needle two", "needle three", "needle four"] {
        for w in [80, 24, 80] {
            app.resize(w, 8);
            finish_previews(&mut app);
            let line = highlighted(&mut app);
            assert!(line.contains(expected), "{w}: {line}");
        }
        keys(&mut app, b"\r");
    }
}

#[test]
fn resize_preserves_a_match_beyond_the_first_scan_batch() {
    let mut app = TuiApp::new(80, 8);
    for i in 1..=40 {
        tool(
            &mut app,
            i,
            "read",
            if i == 40 { "late needle" } else { "other" }.into(),
        );
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("needle"));
    app.resize(62, 8);
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("needle"));
}

#[test]
fn navigation_during_resize_uses_the_selected_source_not_the_partial_scan() {
    let mut app = TuiApp::new(80, 8);
    for i in 1..=40 {
        tool(&mut app, i, "bash", format!("needle {i:02}"));
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[1;5H\x1b[102;6uneedle");
    keys(&mut app, &[b'\r'; 24]);
    finish_previews(&mut app);
    assert!(highlighted(&mut app).contains("needle 25"));
    for (width, input, expected) in [
        (62, &b"\r\r"[..], "needle 27"),
        (80, &b"\x1b[13;2u"[..], "needle 26"),
    ] {
        app.resize(width, 8);
        app.update_search();
        assert!(app.session.search.as_ref().unwrap().preview_pending);
        keys(&mut app, input);
        finish_previews(&mut app);
        let line = highlighted(&mut app);
        assert!(line.contains(expected), "{line}");
    }
}

#[test]
fn query_edit_mid_scan_reflects_only_the_new_query() {
    let (_temp, binding, records) = text_session(&[
        filler("beta marker here"),
        filler("alpha marker"),
        filler(""),
        filler(""),
        filler(""),
        filler(""),
    ]);
    let mut app = TuiApp::new(80, 8);
    app.session.history = Some(Reader::new(binding));
    // Only turn one is applied; the snapshot runs ahead, as when streaming.
    for rec in &records[..3] {
        app.notice(Notice::Committed(rec.clone())).unwrap();
    }

    // The old query's only match is a record the transcript has not applied.
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6ualpha marker");
    finish_previews(&mut app);
    let search = app.session.search.as_ref().unwrap();
    assert!(
        search.full.as_ref().is_some_and(|full| !full.finished()),
        "scan in flight"
    );
    assert_eq!(search.len(), 0);

    // Editing the query restarts the scan; only the new query's hits remain.
    keys(&mut app, b"\x15beta marker");
    finish_previews(&mut app);
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.len(), 1);
    assert_eq!(
        search.hit().and_then(Hit::item),
        Some(app.session.transcript.items()[0].id)
    );
    assert!(
        search.full_hits().is_empty(),
        "no stale-cursor hits from the old query"
    );
    assert!(search.full.as_ref().is_some_and(|full| !full.finished()));
}

#[test]
fn streaming_matches_append_without_moving_the_selection() {
    let mut app = TuiApp::new(80, 8);
    tool(&mut app, 1, "bash", "needle one".into());
    tool(&mut app, 2, "bash", "needle two".into());
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle\r");
    app.update_search();
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.len(), 2);
    let selected = search.hit();
    assert_eq!(
        selected.and_then(Hit::item),
        Some(app.session.transcript.items()[1].id)
    );

    for (text, n) in [
        ("live needle one".to_owned(), 1),
        ("live needle one\n\nlive needle two".to_owned(), 2),
    ] {
        app.notice(Notice::Live {
            rev: Seq(2),
            turn: Some(TurnId(1)),
            tail: LiveTail {
                text,
                ..LiveTail::default()
            }
            .into(),
        })
        .unwrap();
        app.update_live(crate::Paint::Stream);
        app.update_search();
        let search = app.session.search.as_ref().unwrap();
        assert_eq!(search.live.len(), n);
        assert_eq!(search.len(), 2 + n);
        assert_eq!(search.selected, 1);
        assert!(search.hit() == selected, "selection stays on the same hit");
        assert!(search.header(80).contains(&format!("2/{}", 2 + n)));
    }
}

#[test]
fn full_scan_dedupes_a_preview_hit_whose_item_commits_mid_scan() {
    use ion_ai::ContentPart;
    let (_temp, binding, records) = text_session(&[
        filler(""),
        filler("needle output here"),
        filler(""),
        filler(""),
        filler(""),
        filler(""),
    ]);
    let mut app = TuiApp::new(80, 8);
    app.session.history = Some(Reader::new(binding));
    // Turn one is applied; the needle turn sits in the snapshot, unapplied.
    // Locate it by entry rather than guessing record indices: each turn
    // commits several records (started, admitted, answered, settled).
    let needle_at = records
        .iter()
        .position(|rec| {
            matches!(&rec.entry, ion_session::Entry::TurnStarted { input, .. }
                if matches!(&input.parts[..], [ContentPart::Text(t)] if t.starts_with("needle")))
        })
        .unwrap();
    for rec in &records[..needle_at] {
        app.notice(Notice::Committed(rec.clone())).unwrap();
    }
    app.set_mode(Mode::Viewer);
    keys(&mut app, b"\x1b[102;6uneedle");
    finish_previews(&mut app);
    let search = app.session.search.as_ref().unwrap();
    assert!(
        search.full.as_ref().is_some_and(|full| !full.finished()),
        "scan in flight"
    );
    assert_eq!(search.len(), 0);

    // The item commits while the scan is mid-flight; its preview now matches.
    for rec in &records[needle_at..needle_at + 2] {
        app.notice(Notice::Committed(rec.clone())).unwrap();
    }
    finish_previews(&mut app);
    while !app
        .session
        .search
        .as_ref()
        .unwrap()
        .full
        .as_ref()
        .unwrap()
        .finished()
    {
        wait_page(&mut app);
        app.update_search();
    }
    let search = app.session.search.as_ref().unwrap();
    assert_eq!(search.committed.len(), 1);
    assert!(
        search.full_hits().is_empty(),
        "preview wins, no duplicate hit"
    );
    assert_eq!(search.len(), 1);
    assert_eq!(
        search.hit().and_then(Hit::item).map(|id| id.seq),
        Some(records[needle_at].seq)
    );
    assert!(search.header(80).contains("1/1"));
}
