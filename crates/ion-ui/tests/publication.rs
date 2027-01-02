#![allow(clippy::unwrap_used)]

use std::{
    cell::RefCell,
    collections::VecDeque,
    io::{self, Write},
    rc::Rc,
    time::Instant,
};

use ion_agent::Notice;
use ion_ai::{ContentPart, Message, Role};
use ion_session::{Entry, Record, Seq, TurnId, WallMs};
use ion_tui::{Key, Paint, ShadowDiff, TermEvent};
use ion_ui::TuiApp;

#[derive(Default)]
struct Out {
    buf: Vec<u8>,
    armed: bool,
    arm_after: Option<&'static str>,
    blocked: bool,
    accept_lf: bool,
    slack: bool,
    at: Option<usize>,
}

struct Writer(Rc<RefCell<Out>>);

impl Write for Writer {
    fn write(&mut self, s: &[u8]) -> io::Result<usize> {
        let mut out = self.0.borrow_mut();
        if out.blocked {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let ready = out.armed
            && out.arm_after.is_none_or(|needle| {
                std::str::from_utf8(&out.buf)
                    .ok()
                    .is_some_and(|buf| buf.contains(needle))
            });
        let advance = if out.slack {
            b"\x1bD".as_slice()
        } else {
            b"\n"
        };
        if ready && s.starts_with(advance) {
            out.armed = false;
            out.blocked = true;
            out.at = Some(out.buf.len());
            if !out.accept_lf {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            out.buf.push(b'\n');
            return Ok(1);
        }
        out.buf.extend_from_slice(s);
        Ok(s.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn add(app: &mut TuiApp, s: &str) {
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::TurnStarted {
            origin: Default::default(),
            turn: TurnId(1),
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text(s.into())],
            },
            wall_ms: WallMs(0),
        },
    }))
    .unwrap();
}

#[test]
fn cropping_a_rule_above_the_caret_does_not_erase_committed_text() {
    for probe in [true, false] {
        for top in [1, 4, 10, 14, 18] {
            for w in [22, 32, 41, 60, 80, 96] {
                for h in [5, 6, 7, 8, 12, 15, 17, 18, 19, 20, 21, 22, 23, 24, 28] {
                    cropped_dock(top, w, h, probe);
                }
            }
        }
    }
}

fn cropped_dock(top: u16, w: u16, h: u16, probe: bool) {
    let writer = Rc::new(RefCell::new(Out::default()));
    let mut out = ShadowDiff::new(Writer(writer.clone()));
    let mut term = vt100::Parser::new(24, 80, 24);
    let saved = (0..top).map(|n| format!("saved-{n}")).collect::<Vec<_>>();
    term.process(format!("{}\r\n", saved.join("\r\n")).as_bytes());
    out.set_geometry((80, 24));
    out.set_inline_origin(Some((0, top)));
    out.enter_inline(6).unwrap();
    let mut f = ion_tui::Frame::new(80, 24);
    f.put_str(0, 20, &"─".repeat(80), Default::default());
    f.put_str(1, 21, "draft", Default::default());
    f.set_cursor(Some((6, 21)));
    out.paint(f).unwrap();
    term.process(&std::mem::take(&mut writer.borrow_mut().buf));
    term.screen_mut().set_size(h, w);
    let (y, x) = term.screen().cursor_position();
    assert_eq!((x, y), (6, (top + 3).min(h - 1)));
    out.set_geometry((w, h));
    if (w, h) == (80, 24) {
        out.invalidate_geometry((w, h));
    }
    out.clear_resized_dock(|| probe.then_some((x, y))).unwrap();
    term.process(&writer.borrow().buf);
    term.screen_mut().set_scrollback(24);
    assert_eq!(
        term.screen().contents(),
        saved[..usize::from(top.min(h))].join("\n"),
        "{w}×{h} top={top} probe={probe}"
    );
}

#[test]
fn dense_word_changes_fit_in_one_small_fullscreen_update() {
    let writer = Rc::new(RefCell::new(Out::default()));
    let mut out = ShadowDiff::new(Writer(writer.clone()));
    let mut term = vt100::Parser::new(24, 100, 0);
    out.set_geometry((100, 24));
    out.enter_alt(|| None).unwrap();
    for (word, special) in [("aaaa ", "a e\u{301} a + a"), ("bbbb ", "b e\u{301} b + b")] {
        let mut frame = ion_tui::Frame::new(100, 24);
        for y in 0..24 {
            frame.put_str(0, y, &word.repeat(20), Default::default());
        }
        frame.put_str(0, 0, special, Default::default());
        frame.reverse(6..7);
        out.paint(frame).unwrap();
        let bytes = std::mem::take(&mut writer.borrow_mut().buf);
        term.process(&bytes);
        if word == "bbbb " {
            assert_eq!(
                term.screen().contents_between(1, 0, 1, 99),
                word.repeat(20).trim_end()
            );
            assert_eq!(term.screen().cell(0, 2).unwrap().contents(), "e\u{301}");
            assert!(term.screen().cell(0, 6).unwrap().inverse());
            // Count the actual wire update, not the fully materialized frame.
            assert!(bytes.len() < 3072, "dense diff: {} bytes", bytes.len());
        }
    }
}

#[test]
fn joining_emoji_does_not_overwrite_unchanged_neighbors() {
    for (before, after) in [("界OK", "猫OK"), ("👩OK", "👩‍💻OK")] {
        let mut out = ShadowDiff::new(Vec::new());
        out.set_geometry((12, 4));
        out.enter_alt(|| None).unwrap();
        for text in [before, after] {
            let mut f = ion_tui::Frame::new(12, 4);
            f.put_str(0, 0, text, Default::default());
            out.paint(f).unwrap();
        }
        let mut term = vt100::Parser::new(4, 12, 0);
        term.process(&out.into_inner());
        assert_eq!(term.screen().contents_between(0, 2, 0, 4), "OK");
    }
}

#[test]
fn resize_retries_only_undelimited_rows_with_a_known_anchor() {
    for (width, accept_lf) in [(40, false), (40, true), (22, false), (22, true)] {
        let mut app = TuiApp::new(40, 10);
        let writer = Rc::new(RefCell::new(Out::default()));
        let mut out = ShadowDiff::new(Writer(writer.clone()));
        let now = Instant::now();
        let mut events = VecDeque::new();
        app.pump(&mut events, now, &mut out).unwrap();
        {
            let mut writer = writer.borrow_mut();
            writer.armed = true;
            writer.arm_after = Some("FIRSTROW");
            writer.accept_lf = accept_lf;
        }
        add(&mut app, "FIRSTROW\nSECONDROW");
        assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
        let height = if width == 40 { 11 } else { 10 };
        events.push_back(TermEvent::Resize(width, height));
        assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
        assert!(out.shadow().is_none());

        writer.borrow_mut().blocked = false;
        assert_eq!(
            app.pump(&mut events, now, &mut out).unwrap(),
            Some(Paint::Immediate)
        );
        assert_eq!(out.shadow().unwrap().size(), (width, height));
        let writer = writer.borrow();
        let rest = std::str::from_utf8(&writer.buf[writer.at.unwrap()..]).unwrap();
        // At 22 columns the old rules may have wrapped above the cursor.
        // The unprobed pump cannot distinguish that from cropping.
        assert_eq!(
            rest.matches("FIRSTROW").count(),
            usize::from(!accept_lf && width == 40)
        );
        assert_eq!(rest.matches("SECONDROW").count(), 1);
        if width == 22 && !accept_lf {
            assert!(
                !rest.contains("A\r\x1b[10M") && !rest.contains("A\r\x1b[J"),
                "{rest:?}"
            );
        } else if width == 22 {
            // The unprobed resize reserves four more rows from the cleared
            // anchor between the two publication delimiters.
            let (first, second) = rest.split_once("\x1b[10M\r\n\r\n\r\n\r\n").unwrap();
            assert_eq!(first.matches('\n').count(), 1);
            assert_eq!(second.matches('\n').count(), 1);
        }
    }
}

#[test]
fn resize_resumes_a_blocked_styled_list_at_the_acknowledged_source_byte() {
    for accept_lf in [false, true] {
        let mut app = TuiApp::new(22, 18);
        let writer = Rc::new(RefCell::new(Out::default()));
        let mut out = ShadowDiff::new(Writer(writer.clone()));
        let now = Instant::now();
        let mut events = VecDeque::new();
        app.pump(&mut events, now, &mut out).unwrap();
        {
            let mut writer = writer.borrow_mut();
            writer.armed = true;
            writer.arm_after = Some("first-word");
            writer.accept_lf = accept_lf;
        }
        app.notice(Notice::Committed(Record {
            seq: Seq(1),
            entry: Entry::AssistantCommitted {
                turn: TurnId(1),
                attempt: ion_session::AttemptId(1),
                input_rev: Seq(0),
                facts: vec![],
                msg: Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::Text(
                        "- **first-word secondword thirdword fourthword**".into(),
                    )],
                },
                stop: ion_ai::StopReason::EndTurn,
                usage: None,
                response_id: None,
            },
        }))
        .unwrap();
        assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
        events.push_back(TermEvent::Resize(80, 28));
        writer.borrow_mut().blocked = false;
        app.pump(&mut events, now, &mut out).unwrap();
        let writer = writer.borrow();
        let retry = std::str::from_utf8(&writer.buf[writer.at.unwrap()..]).unwrap();
        assert_eq!(
            retry.matches('•').count(),
            usize::from(!accept_lf),
            "{retry:?}"
        );
        assert_eq!(retry.matches("first-word").count(), usize::from(!accept_lf));
        assert_eq!(
            retry.matches("secondword thirdword fourthword").count(),
            1,
            "{retry:?}"
        );
    }
}

#[test]
fn height_shrink_before_lf_never_replays_the_tentative_source_row() {
    for w in [16, 8] {
        let mut app = TuiApp::new(32, 12);
        let writer = Rc::new(RefCell::new(Out::default()));
        let mut out = ShadowDiff::new(Writer(writer.clone()));
        let now = Instant::now();
        let mut events = VecDeque::new();
        app.pump(&mut events, now, &mut out).unwrap();
        writer.borrow_mut().armed = true;
        writer.borrow_mut().arm_after = Some("FIRST");
        add(&mut app, "FIRSTabcdefghijklmnop\nNEXT");
        assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
        let cut = writer.borrow().at.unwrap();
        events.push_back(TermEvent::Resize(w, 4));
        writer.borrow_mut().blocked = false;
        app.pump(&mut events, now, &mut out).unwrap();
        let writer = writer.borrow();
        let rest = std::str::from_utf8(&writer.buf[cut..]).unwrap();
        assert!(!rest.contains("FIR"), "{rest:?}");
        assert_eq!(rest.matches("NEXT").count(), 1, "{rest:?}");
    }
}

#[test]
fn height_shrink_before_ind_retries_the_contained_slack_row() {
    let mut app = TuiApp::new(40, 16);
    let writer = Rc::new(RefCell::new(Out::default()));
    let mut out = ShadowDiff::new(Writer(writer.clone()));
    out.set_inline_origin(Some((0, 7)));
    let now = Instant::now();
    let mut events = VecDeque::new();
    app.pump(&mut events, now, &mut out).unwrap();
    {
        let mut writer = writer.borrow_mut();
        writer.slack = true;
        writer.armed = true;
        writer.arm_after = Some("FIRSTROW");
    }
    add(&mut app, "FIRSTROW\nSECONDROW");
    assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
    assert!(writer.borrow().at.is_some());

    events.push_back(TermEvent::Resize(40, 8));
    writer.borrow_mut().blocked = false;
    assert_eq!(
        app.pump(&mut events, now, &mut out).unwrap(),
        Some(Paint::Immediate)
    );
    let writer = writer.borrow();
    let rest = std::str::from_utf8(&writer.buf[writer.at.unwrap()..]).unwrap();
    assert!(rest.find("\x1b[J").unwrap() < rest.find("FIRSTROW").unwrap());
    assert!(rest.find("FIRSTROW").unwrap() < rest.find("SECONDROW").unwrap());
    assert_eq!(rest.matches("FIRSTROW").count(), 1);
    assert_eq!(rest.matches("SECONDROW").count(), 1);
}

#[test]
fn fullscreen_return_publishes_queued_items_once_after_coalesced_resize() {
    let mut app = TuiApp::new(40, 16);
    let writer = Rc::new(RefCell::new(Out::default()));
    let mut out = ShadowDiff::new(Writer(writer.clone()));
    out.set_inline_origin(Some((0, 12)));
    let now = Instant::now();
    let mut events = VecDeque::new();
    app.pump(&mut events, now, &mut out).unwrap();
    events.push_back(TermEvent::Key(Key::ToggleFullscreen));
    app.pump(&mut events, now, &mut out).unwrap();
    add(&mut app, "HISTORYROW");
    app.pump(&mut events, now, &mut out).unwrap();
    let at = writer.borrow().buf.len();

    events.extend([
        TermEvent::Resize(30, 12),
        TermEvent::Resize(40, 16),
        TermEvent::Key(Key::ToggleFullscreen),
    ]);
    app.pump(&mut events, now, &mut out).unwrap();
    app.pump(&mut events, now, &mut out).unwrap();
    let writer = writer.borrow();
    let buf = std::str::from_utf8(&writer.buf[at..]).unwrap();
    assert_eq!(buf.matches("\x1b[?2026h").count(), 1);
    assert_eq!(buf.matches("\x1b[?2026l").count(), 1);
    assert!(buf.ends_with("\x1b[?2026l"));
    let (_, primary) = buf.split_once("\x1b[?1049l").unwrap();
    let erase = primary
        .find("\x1b[J")
        .unwrap_or_else(|| panic!("{primary:?}"));
    assert!(erase < primary.find("HISTORYROW").unwrap());
    assert_eq!(primary.matches("HISTORYROW").count(), 1);
    // Without CPR after reflow, reserve a fresh dock, then publish two transcript rows.
    assert_eq!(primary.matches('\n').count(), 5 + 2, "{primary:?}");
}

#[test]
fn a_resize_can_cancel_the_untouched_park_without_switching_buffers() {
    for reverse in [false, true] {
        let mut app = TuiApp::new(40, 16);
        let writer = Rc::new(RefCell::new(Out::default()));
        let mut out = ShadowDiff::new(Writer(writer.clone()));
        out.set_inline_origin(Some((0, 5)));
        let now = Instant::now();
        let mut events = VecDeque::new();
        app.pump(&mut events, now, &mut out).unwrap();
        let at = writer.borrow().buf.len();
        writer.borrow_mut().blocked = true;
        events.push_back(TermEvent::Key(Key::ToggleFullscreen));
        assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
        assert_eq!(writer.borrow().buf.len(), at);
        events.push_back(TermEvent::Resize(30, 12));
        if reverse {
            events.push_back(TermEvent::Key(Key::ToggleFullscreen));
        }
        writer.borrow_mut().blocked = false;
        app.pump(&mut events, now, &mut out).unwrap();
        let writer = writer.borrow();
        let bytes = std::str::from_utf8(&writer.buf[at..]).unwrap();
        assert_eq!(bytes.matches("\x1b[?2026h").count(), 1);
        assert_eq!(bytes.matches("\x1b[?2026l").count(), 1);
        assert_eq!(bytes.matches("\x1b[?1049h").count(), usize::from(!reverse));
        if !reverse {
            assert!(
                !bytes
                    .split_once("\x1b[?1049h")
                    .unwrap()
                    .0
                    .contains("\x1b[J")
            );
        }
    }
}

#[test]
fn short_rows_replay_in_bounded_bursts_and_repaint_the_draft() {
    let mut app = TuiApp::new(40, 10);
    let writer = Rc::new(RefCell::new(Out::default()));
    app.admitted(TurnId(1));
    let mut out = ShadowDiff::new(Writer(writer.clone()));
    let now = Instant::now();
    let mut events = VecDeque::new();
    app.pump(&mut events, now, &mut out).unwrap();
    let start = writer.borrow().buf.len();
    let text = (0..256)
        .map(|i| format!("publish:{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    add(&mut app, &text);
    events.push_back(TermEvent::Key(Key::Char('x')));
    assert_eq!(
        app.pump(&mut events, now, &mut out).unwrap(),
        Some(Paint::Immediate)
    );
    assert_eq!(app.composer().text(), "x");
    assert!(out.shadow().unwrap().cells().iter().any(|c| c.ch == 'x'));
    {
        let writer = writer.borrow();
        let burst = std::str::from_utf8(&writer.buf[start..]).unwrap();
        assert_eq!(burst.matches('\n').count(), 128);
        assert!(burst.starts_with("\x1b[?2026h"));
        assert_eq!(burst.matches("\x1b[?2026h").count(), 1);
        assert!(burst.ends_with("\x1b[?2026l"));
        assert_eq!(burst.matches("\x1b[?2026l").count(), 1);
        assert!(!burst.contains("\x1b[J"));
        assert!(!burst.contains("Working"));
        assert!(burst.rfind('x').unwrap() > burst.rfind('\n').unwrap());
    }
    for _ in 0..3 {
        app.pump(&mut events, now, &mut out).unwrap();
    }
    let writer = writer.borrow();
    let s = std::str::from_utf8(&writer.buf[start..]).unwrap();
    assert_eq!(s.matches("publish:").count(), 256);
    assert_eq!(s.matches('\n').count(), 257);
}

fn add_split_reply(app: &mut TuiApp) {
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::AssistantCommitted {
            turn: TurnId(1),
            attempt: ion_session::AttemptId(1),
            input_rev: Seq(0),
            facts: vec![],
            msg: Message {
                role: Role::Assistant,
                parts: vec![ContentPart::Text(format!(
                    "BEGINNING {} ENDING\n\nNEXT",
                    "a".repeat(17_000)
                ))],
            },
            stop: ion_ai::StopReason::EndTurn,
            usage: None,
            response_id: None,
        },
    }))
    .unwrap();
}

#[test]
fn draining_a_tall_paragraph_keeps_the_following_answer_scheduled() {
    for width in [80, 512] {
        let mut app = TuiApp::new(width, 24);
        let writer = Rc::new(RefCell::new(Out::default()));
        let mut out = ShadowDiff::new(Writer(writer.clone()));
        let now = Instant::now();
        let mut events = VecDeque::from([TermEvent::Key(Key::Char('q'))]);
        app.pump(&mut events, now, &mut out).unwrap();
        add_split_reply(&mut app);
        // Both widths split the first paragraph across byte budgets. Only the narrow layout
        // exhausts the row budget when the first paragraph finishes.
        for _ in 0..8 {
            app.pump(&mut events, now, &mut out).unwrap();
        }
        let mut term = vt100::Parser::new(24, width, 0);
        term.process(&writer.borrow().buf);
        let frame = term.screen().contents();
        assert!(
            frame.contains("NEXT") && frame.contains('q'),
            "{width}: {frame}"
        );
    }
}

#[test]
fn resizing_a_budget_split_paragraph_retries_the_whole_unit_or_skips_it() {
    // A height-only resize keeps the known soft wraps. Without a cursor
    // report, even a contained width shrink cannot prove the new offset.
    for (width, height, recoverable) in [(512, 60, true), (420, 60, false), (80, 12, false)] {
        let mut app = TuiApp::new(512, 64);
        let writer = Rc::new(RefCell::new(Out::default()));
        let mut out = ShadowDiff::new(Writer(writer.clone()));
        let now = Instant::now();
        let mut events = VecDeque::from([TermEvent::Key(Key::Char('q'))]);
        app.pump(&mut events, now, &mut out).unwrap();
        add_split_reply(&mut app);
        assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
        let prefix = std::mem::take(&mut writer.borrow_mut().buf);
        assert!(prefix.ends_with(b"aaaaaaaaaa"));
        events.push_back(TermEvent::Resize(width, height));
        for _ in 0..4 {
            app.pump(&mut events, now, &mut out).unwrap();
        }
        let output = writer.borrow();
        let rest = std::str::from_utf8(&output.buf).unwrap();
        for marker in ["BEGINNING", "ENDING"] {
            assert_eq!(rest.matches(marker).count(), usize::from(recoverable));
        }
        assert_eq!(rest.matches("NEXT").count(), 1);
        assert_eq!(app.composer().text(), "q");
        assert!(out.shadow().unwrap().cells().iter().any(|c| c.ch == 'q'));
    }
}

#[test]
fn one_large_row_is_written_in_byte_budgeted_chunks() {
    let mut app = TuiApp::new(512, 8);
    let writer = Rc::new(RefCell::new(Out::default()));
    app.admitted(TurnId(1));
    let mut out = ShadowDiff::new(Writer(writer.clone()));
    let now = Instant::now();
    let mut events = VecDeque::new();
    app.pump(&mut events, now, &mut out).unwrap();
    let glyph = format!("a{}", "\u{0301}".repeat(80));
    add(&mut app, &glyph.repeat(200));
    // First pump publishes the blank separator row and defers the >16 KiB row to the next tick.
    assert_eq!(
        app.pump(&mut events, now, &mut out).unwrap(),
        Some(Paint::Immediate)
    );
    let start = writer.borrow().buf.len();
    events.push_back(TermEvent::Key(Key::Escape));
    assert_eq!(app.pump(&mut events, now, &mut out).unwrap(), None);
    assert_eq!(app.next_action(), Some(ion_ui::Action::Interrupt));
    assert_eq!(writer.borrow().buf.len() - start, 16 * 1024);

    for _ in 0..8 {
        app.pump(&mut events, now, &mut out).unwrap();
    }
    let writer = writer.borrow();
    let s = std::str::from_utf8(&writer.buf[start..]).unwrap();
    assert_eq!(s.matches(&glyph).count(), 200);
    assert!(s.lines().any(|line| line.matches(&glyph).count() == 200));
}
