#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::VecDeque,
    io::{self, Write},
    time::{Duration, Instant},
};

use ion_agent::Notice;
use ion_ai::{ContentPart, Message, Role};
use ion_session::{Entry, LiveTail, Record, Seq, TurnId, WallMs};
use ion_tui::{
    Composer, Decoder, Frame, FrameScheduler, Key, Paint, Picker, PickerRow, ShadowDiff, Style,
    TermEvent, WriteStatus,
};
use ion_ui::{Action, Intent, Mode, Projector, TuiApp};

fn key(key: Key) -> TermEvent {
    TermEvent::Key(key)
}

fn user(seq: u64, text: &str) -> Notice {
    Notice::Committed(Record {
        seq: Seq(seq),
        entry: Entry::TurnStarted {
            origin: Default::default(),
            turn: TurnId(seq),
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text(text.into())],
            },
            wall_ms: WallMs(0),
        },
    })
}

fn live(text: impl Into<String>) -> Notice {
    Notice::Live {
        rev: Seq(1),
        turn: Some(TurnId(1)),
        tail: LiveTail {
            text: text.into(),
            ..LiveTail::default()
        }
        .into(),
    }
}

fn screen(frame: &Frame) -> String {
    frame.cells().iter().map(|c| c.ch).collect()
}

#[test]
fn input_preempts_stream_without_losing_any_characters() {
    let mut app = TuiApp::new(100, 24);
    let mut out = ShadowDiff::new(Vec::new());
    let now = Instant::now();
    let mut events = VecDeque::new();
    app.pump(&mut events, now, &mut out).unwrap();
    app.notice(user(1, "submitted")).unwrap();
    app.notice(live("first live frame")).unwrap();
    assert_eq!(
        app.pump(&mut events, now, &mut out).unwrap(),
        Some(Paint::Stream)
    );

    let alphabet = ['a', 'é', '中', 'x', '🦀'];
    let expected: String = alphabet.iter().copied().cycle().take(500).collect();
    let mut typed = 0;
    let mut stream = 0;
    for (i, c) in expected.chars().enumerate() {
        app.notice(live(format!("snapshot {i}"))).unwrap();
        events.push_back(key(Key::Char(c)));
        if events.len() == 24 || i == 499 {
            let n = events.len();
            let paint = app.pump(&mut events, now, &mut out).unwrap();
            if typed == 0 {
                assert_eq!(paint, Some(Paint::Immediate));
                let shown = screen(out.shadow().unwrap());
                assert!(shown.contains("first live frame"));
                assert!(!shown.contains("snapshot"));
            }
            typed += n;
            let prefix: String = expected.chars().take(typed).collect();
            assert_eq!(app.composer().text(), prefix);
            assert!(events.is_empty());
            stream += usize::from(paint == Some(Paint::Stream));
        }
    }
    assert_eq!(app.composer().text(), expected);
    assert_eq!(app.transcript().live().text, "snapshot 499");
    assert_eq!(stream, 0, "input must not advance the stream deadline");
    assert_eq!(
        app.pump(&mut events, now + Duration::from_millis(16), &mut out)
            .unwrap(),
        Some(Paint::Stream)
    );
    assert!(screen(out.shadow().unwrap()).contains("snapshot 499"));
}

#[test]
fn bounded_input_batch_leaves_the_rest_in_the_queue() {
    let mut app = TuiApp::new(80, 24);
    let mut out = ShadowDiff::new(Vec::new());
    let now = Instant::now();
    let n = FrameScheduler::INPUT_BATCH;
    let mut events = VecDeque::from(vec![key(Key::Char('x')); n + 11]);
    app.pump(&mut events, now, &mut out).unwrap();
    assert_eq!(events.len(), 11);
    assert_eq!(app.composer().text(), "x".repeat(n));
    app.pump(&mut events, now, &mut out).unwrap();
    assert!(events.is_empty());
    assert_eq!(app.composer().text(), "x".repeat(n + 11));
}

#[derive(Default)]
struct ShortWrite {
    buf: Vec<u8>,
    stall: bool,
    flush_stall: bool,
}

impl Write for ShortWrite {
    fn write(&mut self, s: &[u8]) -> io::Result<usize> {
        self.stall = !self.stall;
        if !self.stall {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = s.len().min(7);
        self.buf.extend_from_slice(&s[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_stall = !self.flush_stall;
        if self.flush_stall {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }
}

#[test]
fn shadow_only_advances_after_the_entire_write_and_flush() {
    let mut want = ShadowDiff::new(Vec::new());
    let mut got = ShadowDiff::new(ShortWrite::default());
    let mut first = Frame::new(12, 3);
    first.put_str(
        0,
        0,
        "e\u{301}界🦀",
        Style {
            bold: true,
            ..Style::default()
        },
    );
    first.set_cursor(Some((5, 0)));
    assert_eq!(want.paint(first.clone()).unwrap(), WriteStatus::Drained);
    assert_eq!(got.paint(first.clone()).unwrap(), WriteStatus::Accepted);
    assert!(got.shadow().is_none());
    while got.drain().unwrap() == WriteStatus::Accepted {
        assert!(got.shadow().is_none());
    }
    assert_eq!(got.shadow(), Some(&first));

    let mut second = first.clone();
    second.put_str(2, 0, "x", Style::default());
    second.put_str(10, 2, "界", Style::default());
    assert_eq!(second.cells()[1].ch, ' ');
    assert_eq!(second.cells()[2].ch, 'x');
    assert_eq!(second.cells()[35].width, 0);
    assert_eq!(want.paint(second.clone()).unwrap(), WriteStatus::Drained);
    assert_eq!(got.paint(second.clone()).unwrap(), WriteStatus::Accepted);
    let mut spare = got.frame(12, 3);
    spare.put_str(0, 0, "unsubmitted", Style::default());
    assert_eq!(got.shadow(), Some(&first));
    while got.drain().unwrap() == WriteStatus::Accepted {
        assert_eq!(got.shadow(), Some(&first));
    }
    assert_eq!(got.shadow(), Some(&second));
    assert_eq!(got.frame(10, 3), Frame::new(10, 3));
    assert_eq!(got.shadow(), Some(&second));
    let expected = want.into_inner();
    assert!(expected.starts_with(b"\x1b[?2026h"));
    assert!(expected.ends_with(b"\x1b[?2026l"));
    assert_eq!(got.into_inner().buf, expected);
}

#[test]
fn full_draft_rows_leave_a_cursor_cell_before_wrapping() {
    let mut app = TuiApp::new(12, 24);
    let mut out = ShadowDiff::new(Vec::new());
    let mut events = VecDeque::new();
    let mut cursor = |event| {
        events.push_back(event);
        app.pump(&mut events, Instant::now(), &mut out).unwrap();
        out.shadow().unwrap().cursor().unwrap()
    };
    let (_, y) = cursor(TermEvent::Paste("12345678".into()));
    assert_eq!(cursor(key(Key::Char('界'))), (11, y));
    assert_eq!(cursor(key(Key::Char('a'))), (2, y));
    assert_eq!(cursor(key(Key::Up)), (2, y - 1));
    assert_eq!(cursor(key(Key::End)), (11, y - 1));
}

#[test]
fn inline_scrolls_sealed_items_once_and_disclosure_preserves_the_editor() {
    let mut app = TuiApp::new(100, 24);
    let mut out = ShadowDiff::new(Vec::new());
    let now = Instant::now();
    let mut events = VecDeque::from([
        TermEvent::Paste(format!("{}\nlast line", "draft".repeat(14))),
        key(Key::Left),
    ]);
    app.notice(user(1, "sealed-inline")).unwrap();
    app.pump(&mut events, now, &mut out).unwrap();
    let text = app.composer().text().to_owned();
    let caret = app.composer().caret();
    assert_eq!(app.composer().wrap_width(), 98);

    events.push_back(key(Key::Ctrl('o')));
    app.pump(&mut events, now, &mut out).unwrap();
    assert_eq!(app.mode(), Mode::Inline);
    assert!(out.shadow().unwrap().cursor().is_some());
    assert!(screen(out.shadow().unwrap()).contains("last line"));
    assert_eq!(app.composer().text(), text);
    assert_eq!(app.composer().caret(), caret);
    assert!(!screen(out.shadow().unwrap()).contains("sealed-inline"));
    app.notice(user(2, "sealed-while-viewing")).unwrap();
    app.pump(&mut events, now, &mut out).unwrap();

    events.push_back(key(Key::Ctrl('o')));
    app.pump(&mut events, now, &mut out).unwrap();
    assert_eq!(app.mode(), Mode::Inline);
    assert_eq!(app.composer().text(), text);
    assert_eq!(app.composer().caret(), caret);

    events.extend([TermEvent::Resize(56, 24), key(Key::Up)]);
    assert_eq!(
        app.pump(&mut events, now, &mut out).unwrap(),
        Some(Paint::Immediate)
    );
    assert_eq!(app.composer().text(), text);
    assert_eq!(app.composer().caret(), 62);
    assert_eq!(app.composer().wrap_width(), 54);
    assert_eq!(out.shadow().unwrap().size(), (56, 24));
    app.notice(user(2, "sealed-while-viewing")).unwrap();
    app.pump(&mut events, now, &mut out).unwrap();
    let bytes = String::from_utf8(out.into_inner()).unwrap();
    for escape in ["\x1b[?1049", "\x1b[3J", "\x1b[?1002h"] {
        assert!(!bytes.contains(escape), "{escape:?}: {bytes:?}");
    }
    assert_eq!(bytes.matches("sealed-inline").count(), 1);
    assert_eq!(bytes.matches("sealed-while-viewing").count(), 1);
    assert_eq!(bytes.matches("ion\x1b[0m").count(), 1);
}

#[test]
fn prompt_history_direction_and_literal_paste() {
    let mut c = Composer::default();
    c.set_wrap_width(20);
    c.remember("older\nentry".into()).unwrap();
    c.remember("newer\nentry".into()).unwrap();
    c.insert("a👩🏽‍💻z");
    c.key(Key::Left);
    let caret = c.caret();
    c.key(Key::Up);
    assert_eq!(c.caret(), 0);
    assert_eq!(c.text(), "a👩🏽‍💻z");
    c.key(Key::Up);
    assert_eq!((c.text(), c.caret()), ("newer\nentry", 0));
    c.key(Key::Up);
    assert_eq!((c.text(), c.caret()), ("older\nentry", 0));
    c.key(Key::Down);
    assert_eq!(c.caret(), 6);
    c.key(Key::Down);
    assert_eq!((c.text(), c.caret()), ("newer\nentry", 11));
    c.key(Key::Down);
    assert_eq!((c.text(), c.caret()), ("a👩🏽‍💻z", caret));
    c.key(Key::Backspace);
    assert_eq!(c.text(), "az");
    assert_eq!(c.caret(), 1);
    c.insert("\r\n\x03\n");
    assert_eq!(c.text(), "a\r\n\x03\nz");

    let mut app = TuiApp::new(80, 24);
    app.step(TermEvent::Paste("one\ntwo\n".into()), None)
        .unwrap();
    assert_eq!(app.composer().text(), "one\ntwo\n");
    assert_eq!(app.next_action(), None);
    app.step(key(Key::Enter), None).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "one\ntwo\n".into()
        })
    );
    app.admitted(TurnId(1));
    app.step(TermEvent::Paste("steer".into()), None).unwrap();
    app.step(key(Key::Enter), None).unwrap();
    assert_eq!(app.next_action(), None);
    app.step(key(Key::AltUp), None).unwrap();
    assert_eq!(app.composer().text(), "steer");
    app.step(key(Key::Ctrl('u')), None).unwrap();
    app.step(key(Key::Char('y')), None).unwrap();
    app.step(key(Key::AltEnter), None).unwrap();
    assert_eq!(app.next_action(), None);
    app.notice(Notice::TurnSettled {
        continuation: None,
        rev: ion_session::Seq(0),
        turn: TurnId(1),
        outcome: ion_session::TurnOutcome::Completed,
    })
    .unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::FollowUp,
            text: "y".into()
        })
    );
    app.step(key(Key::Ctrl('d')), None).unwrap();
    assert_eq!(app.next_action(), None);
    app.admitted(TurnId(2));
    app.notice(Notice::TurnSettled {
        continuation: None,
        rev: ion_session::Seq(0),
        turn: TurnId(2),
        outcome: ion_session::TurnOutcome::Completed,
    })
    .unwrap();
    app.step(key(Key::Ctrl('d')), None).unwrap();
    assert_eq!(app.next_action(), Some(Action::Exit));
}

#[test]
fn decoder_preserves_split_utf8_csi_ss3_kitty_and_paste() {
    let buf = "🦀é\x1b[A\x1bOB\x1bOH\x1b[4~\x1b[3~\x1b[99;5u\x0f\r\x1b[13;2u\x1b\r\x1b[955;1u\x1b[97:65;2u\x1b[97;1:3u\x1b[200~a\n界\x1b[A\x1b[201~";
    let expected = [
        key(Key::Char('🦀')),
        key(Key::Char('é')),
        key(Key::Up),
        key(Key::Down),
        key(Key::Home),
        key(Key::End),
        key(Key::Delete),
        key(Key::Ctrl('c')),
        key(Key::Ctrl('o')),
        key(Key::Enter),
        key(Key::ShiftEnter),
        key(Key::AltEnter),
        key(Key::Char('λ')),
        key(Key::Char('A')),
        TermEvent::Paste("a\n界\x1b[A".into()),
    ];
    for split in 0..=buf.len() {
        let (a, b) = buf.as_bytes().split_at(split);
        let mut decoder = Decoder::default();
        let mut events = decoder.feed(a);
        events.extend(decoder.feed(b));
        assert_eq!(events, expected, "byte split at {split}");
    }
    let mut decoder = Decoder::default();
    let events: Vec<_> = buf.bytes().flat_map(|b| decoder.feed(&[b])).collect();
    assert_eq!(events, expected);
    assert!(decoder.feed(b"\x1b").is_empty());
    assert_eq!(decoder.expire_escape(), [key(Key::Escape)]);
}

#[test]
fn streaming_holds_open_fences_and_tables_until_the_block_closes() {
    let mut tail = LiveTail {
        text: "Intro\n```rust\nfn demo() {}".into(),
        ..LiveTail::default()
    };
    let projection = Projector::live(&tail);
    assert_eq!(projection.complete, "Intro\n");
    assert_eq!(projection.held, "```rust\nfn demo() {}");
    tail.text += "\n```";
    assert_eq!(Projector::live(&tail).complete, "Intro\n");
    tail.text += "\n";
    assert_eq!(Projector::live(&tail).held, "");
    tail.text += "\n| one | two |\n|---|---|\n| x";
    assert_eq!(Projector::live(&tail).held, "| one | two |\n|---|---|\n| x");
    tail.text += " | y |\n\n";
    assert_eq!(Projector::live(&tail).held, "");

    let mut app = TuiApp::new(80, 24);
    let mut out = ShadowDiff::new(Vec::new());
    let mut events = VecDeque::new();
    let now = Instant::now();
    app.pump(&mut events, now, &mut out).unwrap();
    app.notice(user(1, "prompt")).unwrap();
    app.notice(live("Intro\n```rust\nfn demo() {}")).unwrap();
    app.pump(&mut events, now, &mut out).unwrap();
    assert_eq!(app.transcript().items().len(), 1);
    assert!(screen(out.shadow().unwrap()).contains("fn demo() {}"));
    let output = String::from_utf8(out.into_inner()).unwrap();
    let (_, tail) = output.split_once("ion\x1b[0m").unwrap();
    assert_eq!(tail.matches("\n\x1b[?7h").count(), 3);
    assert!(tail.contains("rust"));
    assert!(!tail.contains("```rust"));
}

#[test]
fn progressive_picker_anchors_the_selection_and_accepts_only_a_painted_row() {
    fn row(id: u32, available: bool) -> PickerRow<u32> {
        PickerRow {
            id,
            label: format!("row {id}"),
            available,
        }
    }
    let mut p = Picker::default();
    let mut frame = Frame::new(40, 24);
    let mut out = ShadowDiff::new(ShortWrite::default());
    p.replace((1..=12).map(|id| row(id, id != 3)).collect());
    assert_eq!(p.reveal(11).len(), 11);
    assert_eq!(p.key(Key::Enter), None);
    p.replace((0..=12).map(|id| row(id, id != 3)).collect());
    assert_eq!(p.selected().unwrap().id, 1);
    p.paint(&mut frame, 0, 0);
    assert_eq!(p.visible().len(), 13);
    assert_eq!(out.paint(frame.clone()).unwrap(), WriteStatus::Accepted);
    p.acknowledge(&out);
    assert_eq!(p.key(Key::Enter), None);
    while out.drain().unwrap() == WriteStatus::Accepted {}
    p.acknowledge(&out);
    assert_eq!(p.key(Key::Enter), Some(1));
    // An unrelated redraw is pending while the user confirms the visible row.
    p.paint(&mut frame, 0, 0);
    assert_eq!(p.key(Key::Enter), Some(1));
    p.key(Key::Down);
    assert_eq!(p.key(Key::Enter), None);
    p.replace(
        (20..=24)
            .rev()
            .map(|id| row(id, true))
            .chain((1..=12).map(|id| row(id, id != 3)))
            .collect(),
    );
    assert_eq!(p.selected().unwrap().id, 2);
    assert_eq!(p.key(Key::Enter), None);
    p.paint(&mut frame, 0, 0);
    out.paint(frame.clone()).unwrap();
    while out.drain().unwrap() == WriteStatus::Accepted {}
    p.acknowledge(&out);
    assert_eq!(p.key(Key::Enter), Some(2));
    p.replace(vec![row(30, true)]);
    p.paint(&mut frame, 0, 0);
    assert_eq!(p.selected(), None);
    assert_eq!(p.key(Key::Enter), None);
    p.replace((1..=12).map(|id| row(id, id != 3)).collect());
    assert_eq!(p.selected().unwrap().id, 2);
    p.key(Key::Down);
    p.paint(&mut frame, 0, 0);
    assert_eq!(p.selected().unwrap().id, 3);
    assert!(frame.cells().iter().any(|c| c.style.dim));
    assert_eq!(p.key(Key::Enter), None);
}

#[test]
fn escape_closes_picker_and_invalidates_the_painted_choice() {
    let mut p = Picker::default();
    p.replace(vec![PickerRow {
        id: 1,
        label: "model".into(),
        available: true,
    }]);
    let mut frame = Frame::new(30, 10);
    p.paint(&mut frame, 0, 0);
    let mut out = ShadowDiff::new(Vec::new());
    out.paint(frame).unwrap();
    p.acknowledge(&out);
    assert_eq!(p.key(Key::Enter), Some(1));
    assert_eq!(p.key(Key::Escape), None);
    assert!(p.visible().is_empty());
    p.acknowledge(&out);
    assert_eq!(p.key(Key::Enter), None);
}
