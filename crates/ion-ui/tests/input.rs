#![allow(clippy::unwrap_used)]

use std::{collections::VecDeque, time::Instant};

use ion_tui::{Composer, Decoder, Frame, Key, ShadowDiff, Style, TermEvent};
use ion_ui::TuiApp;

#[test]
fn double_escape_waits_for_alt_arrows_before_emitting_both_keys() {
    let mut dec = Decoder::default();
    for split in 0..=2 {
        let bytes = b"\x1b\x1b";
        assert!(dec.feed(&bytes[..split]).is_empty());
        assert!(dec.feed(&bytes[split..]).is_empty());
        assert_eq!(
            dec.expire_escape(),
            [TermEvent::Key(Key::Escape), TermEvent::Key(Key::Escape)]
        );
        assert!(dec.expire_escape().is_empty());
    }
    assert!(dec.feed(b"\x1b\x1b").is_empty());
    assert_eq!(dec.feed(b"[A"), [TermEvent::Key(Key::AltUp)]);
    assert!(dec.feed(b"\x1b\x1bO").is_empty());
    assert_eq!(dec.feed(b"B"), [TermEvent::Key(Key::AltDown)]);
}

#[test]
fn delayed_paste_delimiters_never_dispatch_embedded_returns() {
    let start = b"\x1b[200~";
    let end = b"\x1b[201~";
    for i in 1..start.len() {
        for j in 1..end.len() {
            let mut dec = Decoder::default();
            let mut app = TuiApp::new(80, 24);
            for chunk in [
                &start[..i],
                &start[i..],
                b"hello\rworld",
                &end[..j],
                &end[j..],
            ] {
                for event in dec.feed(chunk).into_iter().chain(dec.expire_escape()) {
                    assert!(matches!(
                        event,
                        TermEvent::Paste(_) | TermEvent::Key(Key::Escape)
                    ));
                    app.step(event, None).unwrap();
                    assert_eq!(app.next_action(), None);
                }
            }
            assert_eq!(app.composer().text(), "hello\nworld");
            assert!(!dec.input_pending());
        }
    }
}

#[test]
fn incomplete_and_oversized_csi_recover_without_inserting_parameters() {
    let mut dec = Decoder::default();
    assert!(dec.feed(b"\x1b").is_empty());
    assert_eq!(dec.feed(b"[A"), [TermEvent::Key(Key::Up)]);
    assert!(dec.feed(b"\x1b[13;").is_empty());
    assert!(dec.expire_escape().is_empty());
    assert_eq!(dec.feed(b"x"), [TermEvent::Key(Key::Char('x'))]);
    assert!(
        dec.feed(format!("\x1b[{}", "0".repeat(100)).as_bytes())
            .is_empty()
    );
    assert_eq!(dec.feed(b"12uY"), [TermEvent::Key(Key::Char('Y'))]);
    assert_eq!(dec.feed(b"\x1b[1\x03"), [TermEvent::Key(Key::Ctrl('c'))]);
}

#[test]
fn ctrl_alt_chords_do_not_trigger_plain_control_shortcuts() {
    let mut dec = Decoder::default();
    for chord in [
        b"\x1b[99;7u".as_slice(),
        b"\x1b[111;7u",
        b"\x1b[27;7;99~",
        b"\x1b[93;7:3u",
        b"\x1b[93;8u",
        b"\x1b[93;263u",
        b"\x1b\x03",
    ] {
        assert!(dec.feed(chord).is_empty());
    }
    assert_eq!(
        dec.feed(b"\x1f\x1b[45;5u"),
        [const { TermEvent::Key(Key::Ctrl('-')) }; 2]
    );
    assert_eq!(dec.feed(b"\x1b[111;5u"), [TermEvent::Key(Key::Ctrl('o'))]);
    assert_eq!(
        dec.feed(b"\x1b[27;7;93~\x1b[93;71u"),
        [const { TermEvent::Key(Key::JumpBack) }; 2]
    );
}

#[test]
fn repeated_and_unbound_enter_chords_never_submit_or_queue() {
    let mut dec = Decoder::default();
    for chord in [
        "13;5u", "57414;5u", "27;5;13~", "13;4u", "13;6u", "13;1:3u", "13;1:4u",
    ] {
        assert!(
            dec.feed(format!("\x1b[{chord}").as_bytes()).is_empty(),
            "{chord}"
        );
    }
    assert_eq!(dec.feed(b"\x1b[13;2~"), [TermEvent::Key(Key::ShiftEnter)]);
    let mut app = TuiApp::new(80, 24);
    let events = dec.feed(b"x\x1b[120;1:2u\x1b[1;1:2D\x1b[13;1:2u\x1b[57414;3:2u");
    assert_eq!(
        &events[1..],
        [Key::Char('x'), Key::Left, Key::Enter, Key::AltEnter].map(TermEvent::Repeat)
    );
    for event in events {
        app.step(event, None).unwrap();
    }
    assert_eq!(app.composer().text(), "xx");
    assert_eq!(app.composer().caret(), 1);
    assert_eq!(app.next_action(), None);
}

#[test]
fn keypad_input_uses_logical_keys_and_preserves_modifiers() {
    let mut dec = Decoder::default();
    for (n, ch) in (57399..).zip("0123456789./*-+".chars()) {
        assert_eq!(
            dec.feed(format!("\x1b[{n};129u").as_bytes()),
            [TermEvent::Key(Key::Char(ch))]
        );
    }
    for (seq, key) in [
        ("57414", Key::Enter),
        ("57414;2", Key::ShiftEnter),
        ("57414;3", Key::AltEnter),
        ("57415", Key::Char('=')),
        ("57416", Key::Char(',')),
        ("57417;5", Key::WordLeft),
        ("57419;3", Key::AltUp),
        ("57420;3", Key::AltDown),
        ("57422", Key::PageDown),
        ("57424;5", Key::CtrlEnd),
        ("57426;5", Key::DeleteWordForward),
    ] {
        assert_eq!(
            dec.feed(format!("\x1b[{seq}u").as_bytes()),
            [TermEvent::Key(key)],
            "{seq}"
        );
    }
    assert!(
        dec.feed(b"\x1b[57414;1:3u\x1b[57425u\x1b[M\x1bO")
            .is_empty()
    );
    assert_eq!(dec.feed(b"M"), [TermEvent::Key(Key::Enter)]);
}

#[test]
fn kitty_shortcuts_use_layout_fallback_without_remapping_text_or_ascii() {
    let mut dec = Decoder::default();
    for (seq, key) in [
        ("1089::99;5", Key::Ctrl('c')),
        ("1103::122;69", Key::Ctrl('z')),
        ("1079:1047:112;6:1", Key::CtrlShift('p')),
        ("107::118;5", Key::Ctrl('k')),
        ("47::91;5", Key::Ctrl('/')),
        ("1089::99;1", Key::Char('с')),
        ("1089:1057:99;2", Key::Char('С')),
        ("9;193", Key::Tab),
    ] {
        let events = dec.feed(format!("\x1b[{seq}u").as_bytes());
        assert_eq!(events, [TermEvent::Key(key)], "{seq}");
    }
    assert_eq!(
        dec.feed(b"\x1b[1089::99;5:2u"),
        [TermEvent::Repeat(Key::Ctrl('c'))]
    );
    assert!(dec.feed(b"\x1b[1089::99;5:3u").is_empty());
}

#[test]
fn end_owns_the_current_soft_wrapped_row() {
    let mut c = Composer::default();
    c.set_wrap_width(3);
    c.insert("abcdefghi");
    c.key(Key::Home);
    assert_eq!(c.caret(), 6);
    c.key(Key::End);
    assert_eq!(c.caret(), 9);
    c.key(Key::Up);
    c.key(Key::End);
    assert_eq!(c.caret(), 6);
    c.key(Key::Home);
    assert_eq!(c.caret(), 3);
}

#[test]
fn a_single_column_renders_wide_glyphs_as_placeholders() {
    let mut frame = Frame::new(1, 1);
    frame.put_str(0, 0, "👩🏽‍💻", Style::default());
    assert_eq!(frame.cells()[0].ch, '�');
    assert_eq!(frame.cells()[0].width, 1);

    let mut app = TuiApp::new(1, 6);
    let mut out = ShadowDiff::new(Vec::new());
    let mut events = VecDeque::from([TermEvent::Paste("界\n👩🏽‍💻".into())]);
    app.pump(&mut events, Instant::now(), &mut out).unwrap();
    assert_eq!(
        out.shadow()
            .unwrap()
            .cells()
            .iter()
            .filter(|c| c.ch == '�')
            .count(),
        2
    );
    assert!(out.into_inner().windows(5).any(|w| w == b"\x1b[?7l"));
}

#[test]
fn oversized_paste_reports_error_instead_of_truncating() {
    let mut dec = Decoder::default();
    let buf = vec![b'x'; 1024 * 1024];
    let mut app = TuiApp::new(80, 24);
    app.step(TermEvent::Paste("draft".into()), None).unwrap();
    assert!(dec.feed(b"\x1b[200~").is_empty());
    assert!(dec.feed(&buf).is_empty());
    assert!(dec.feed(b"\ny\x1b[20").is_empty());
    let mut events = VecDeque::from(dec.feed(b"1~"));
    assert_eq!(events, [TermEvent::PasteTooLarge]);
    let mut out = ShadowDiff::new(Vec::new());
    app.pump(&mut events, Instant::now(), &mut out).unwrap();
    assert_eq!(app.composer().text(), "draft");
    assert_eq!(app.next_action(), None);
    let bytes = out.into_inner();
    assert!(
        String::from_utf8_lossy(&bytes).contains("Paste exceeded 1 MiB limit and was discarded")
    );

    assert!(dec.feed(b"\x1b[200~").is_empty());
    assert!(dec.feed(&buf).is_empty());
    assert_eq!(
        dec.feed(b"\x1b[201~"),
        [TermEvent::Paste(String::from_utf8(buf).unwrap())]
    );
}

#[test]
fn ctrl_c_aborts_paste_without_submitting_or_interrupting() {
    for abort in [
        b"\x03".as_slice(),
        b"\x1b[99;5u",
        b"\x1b[99:67;5:1u",
        b"\x1b[1089::99;5u",
        b"\x1b[27;5;99~",
    ] {
        for running in [false, true] {
            let mut dec = Decoder::default();
            let mut app = TuiApp::new(80, 24);
            if running {
                app.admitted(ion_session::TurnId(1));
            }
            assert!(dec.feed(b"\x1b[200~\nfirst\x1b").is_empty());
            for &b in abort {
                assert!(dec.feed(&[b]).is_empty());
            }
            assert!(dec.feed(b"/quit\r\x1b[20").is_empty());
            assert!(dec.expire_escape().is_empty());
            let events = dec.feed(b"1~z");
            assert_eq!(
                events,
                [TermEvent::PasteAborted, TermEvent::Key(Key::Char('z'))]
            );
            for event in events {
                app.step(event, None).unwrap();
            }
            assert_eq!(app.composer().text(), "z");
            assert_eq!(app.next_action(), None);
        }
    }
}

#[test]
fn sgr_mouse_routes_selection_and_vertical_wheel_only() {
    use ion_tui::Pointer;
    let mut dec = Decoder::default();
    assert!(dec.feed(b"\x1b[<64;1;").is_empty());
    assert!(dec.expire_escape().is_empty());
    assert_eq!(
        dec.feed(b"2M\x1b[<65;1;2M\x1b[<0;1;2M\x1b[<32;8;2M\x1b[<0;8;2m\x1b[<64;1;2m\x1b[<96;1;2M\x1b[<66;1;2Mx"),
        [
            TermEvent::MouseWheel(-1),
            TermEvent::MouseWheel(1),
            TermEvent::Pointer { kind: Pointer::Down, x: 0, y: 1 },
            TermEvent::Pointer { kind: Pointer::Drag, x: 7, y: 1 },
            TermEvent::Pointer { kind: Pointer::Up, x: 7, y: 1 },
            TermEvent::Key(Key::Char('x')),
        ]
    );
}

#[test]
fn a_space_after_a_full_row_moves_the_caret_before_the_next_word() {
    let mut app = TuiApp::new(8, 8);
    let mut out = ShadowDiff::new(Vec::new());
    let mut send = |event| {
        app.pump(&mut VecDeque::from([event]), Instant::now(), &mut out)
            .unwrap();
        out.shadow().unwrap().cursor().unwrap()
    };
    let full = send(TermEvent::Paste("x".repeat(6)));
    let next = send(TermEvent::Key(Key::Char(' ')));
    assert!(next.0 < full.0, "{full:?} -> {next:?}");
    assert_eq!(send(TermEvent::Key(Key::Left)).0, full.0);
    assert_eq!(send(TermEvent::Key(Key::Ctrl('e'))), next);
    assert_eq!(send(TermEvent::Key(Key::Char('a'))), (next.0 + 1, next.1));
    assert_eq!(app.composer().text(), "xxxxxx a");
}

#[test]
fn tabs_render_as_spaces_not_replacement() {
    let mut app = TuiApp::new(10, 8);
    let mut out = ShadowDiff::new(Vec::new());
    let mut events = VecDeque::from([TermEvent::Paste("a\tb\tz".into())]);
    app.pump(&mut events, Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let text: String = frame.cells()[40..60].iter().map(|c| c.ch).collect();
    assert_eq!(text, " a   b     z        ");
    assert_eq!(frame.cursor(), Some((2, 5)));
    assert_eq!(app.composer().text(), "a\tb\tz");
}

#[test]
fn draft_recall_is_bounded_by_count_not_paste_bytes() {
    let mut c = Composer::default();
    c.set_wrap_width(512);
    for i in 0..205 {
        c.remember(format!("entry {i}")).unwrap();
    }
    for _ in 0..205 {
        c.key(Key::Up);
    }
    assert_eq!(c.text(), "entry 5");

    let mut c = Composer::default();
    c.set_wrap_width(512);
    c.remember("old".into()).unwrap();
    c.remember("a".repeat(512 * 1024)).unwrap();
    c.remember("b".repeat(512 * 1024)).unwrap();
    c.remember("z".repeat(1024 * 1024 + 1)).unwrap();
    c.key(Key::Up);
    assert!(c.text().starts_with('z'));
    c.key(Key::Up);
    assert!(c.text().starts_with('b'));
    c.key(Key::Up);
    assert!(c.text().starts_with('a'));
    c.key(Key::Up);
    assert_eq!(c.text(), "old");
    c.remember("new".into()).unwrap();
    assert_eq!(c.text(), "old");
    c.key(Key::Up);
    assert_eq!(c.text(), "old");
}

#[test]
fn browsing_and_editing_history_preserve_the_draft_caret_and_undo() {
    let mut c = Composer::default();
    c.set_wrap_width(40);
    c.remember("first".into()).unwrap();
    c.remember("second".into()).unwrap();
    c.paste("my 🐈 draft");
    c.key(Key::Left);
    let caret = c.caret();
    for key in [Key::Up, Key::Up, Key::Up] {
        c.key(key);
    }
    assert_eq!(c.text(), "first");
    c.key(Key::Ctrl('-'));
    assert_eq!((c.text(), c.caret()), ("my 🐈 draft", caret));

    c.key(Key::Up);
    c.key(Key::Up);
    c.key(Key::End);
    c.paste(" edited");
    assert_eq!(c.text(), "second edited");
    c.key(Key::Down);
    c.key(Key::Up);
    assert_eq!(c.text(), "second edited");
    c.key(Key::Ctrl('-'));
    assert_eq!(c.text(), "second");
    c.key(Key::Down);
    assert_eq!((c.text(), c.caret()), ("my 🐈 draft", caret));
    c.key(Key::Ctrl('-'));
    assert_eq!(c.text(), "");
}

#[test]
fn word_keys_are_atomic_and_edit_the_draft_during_a_turn() {
    let mut app = TuiApp::new(80, 24);
    app.admitted(ion_session::TurnId(1));
    let mut dec = Decoder::default();
    for &b in b"one two three\x1bb\x1b[1;5D\x1bd\x1bf\x1b\x7f" {
        for event in dec.feed(&[b]) {
            app.step(event, None).unwrap();
        }
    }
    assert_eq!(app.composer().text(), "one  ");
    assert_eq!(app.next_action(), None);
    for event in dec.feed(b"more\x17\x1b\x08\x0aline\r") {
        app.step(event, None).unwrap();
    }
    assert_eq!(
        app.next_action(),
        Some(ion_ui::Action::Submit {
            intent: ion_ui::Intent::Steer(ion_session::TurnId(1)),
            text: "\nline".into(),
        })
    );

    assert_eq!(
        dec.feed(b"\x1b[1;3C\x1b[1;3D\x1b[1;5C\x1b[3;3~"),
        [
            TermEvent::Key(Key::WordRight),
            TermEvent::Key(Key::WordLeft),
            TermEvent::Key(Key::WordRight),
            TermEvent::Key(Key::DeleteWordForward),
        ]
    );
}

#[test]
fn line_kills_respect_hard_lines_and_graphemes() {
    let mut c = Composer::default();
    c.set_wrap_width(3);
    c.insert("first\r\n界next\nlast");
    c.key(Key::Ctrl('a'));
    c.key(Key::Left);
    c.key(Key::Ctrl('a'));
    assert_eq!(c.caret(), "first\r\n".len());
    c.key(Key::Right);
    c.key(Key::Ctrl('k'));
    assert_eq!(c.text(), "first\r\n界\nlast");
    c.key(Key::Ctrl('u'));
    assert_eq!(c.text(), "first\r\n\nlast");
    c.key(Key::Left);
    c.key(Key::Ctrl('e'));
    assert_eq!(c.caret(), "first".len());
}

#[test]
fn ctrl_minus_undoes_mid_draft_multiline_paste_and_ctrl_c_clear_with_caret() {
    let mut app = TuiApp::new(80, 24);
    app.step(TermEvent::Paste("hello world".into()), None)
        .unwrap();
    for _ in 0..5 {
        app.step(TermEvent::Key(Key::Left), None).unwrap();
    }
    let caret = app.composer().caret();
    assert_eq!(caret, "hello ".len());
    app.step(TermEvent::Paste("line1\nline2\n".into()), None)
        .unwrap();
    assert_eq!(app.composer().text(), "hello line1\nline2\nworld");

    app.step(TermEvent::Key(Key::Ctrl('-')), None).unwrap();
    assert_eq!(app.composer().text(), "hello world");
    assert_eq!(app.composer().caret(), caret);

    app.step(TermEvent::Key(Key::Ctrl('c')), None).unwrap();
    assert_eq!(app.composer().text(), "");
    app.step(TermEvent::Key(Key::Ctrl('-')), None).unwrap();
    assert_eq!(app.composer().text(), "hello world");
    assert_eq!(app.composer().caret(), caret);
}

#[test]
fn paste_normalizes_terminal_line_breaks_as_one_undoable_edit() {
    let mut c = Composer::default();
    c.insert("prefix\r\n");
    c.paste("one\r\ntwo\rthree\n");
    assert_eq!(c.text(), "prefix\r\none\ntwo\nthree\n");
    assert!(c.key(Key::Ctrl('z')));
    assert_eq!(c.text(), "prefix\r\n");
}

#[test]
fn undo_reverses_typing_and_deletes_before_the_paste() {
    let mut c = Composer::default();
    c.paste("界a");
    c.key(Key::Char('b'));
    c.key(Key::Backspace);
    c.key(Key::Left);
    c.key(Key::Delete);
    assert_eq!(c.text(), "界");
    for (text, caret) in [("界a", 3), ("界ab", 5), ("界a", 4), ("", 0)] {
        assert!(c.key(Key::Ctrl('z')));
        assert_eq!((c.text(), c.caret()), (text, caret));
    }
}

#[test]
fn undo_after_stop_keeps_the_restored_prompts() {
    let mut app = TuiApp::new(80, 24);
    for event in [
        TermEvent::Paste("first".into()),
        TermEvent::Key(Key::Enter),
        TermEvent::Paste("second".into()),
        TermEvent::Key(Key::AltEnter),
        TermEvent::Paste("draft".into()),
        TermEvent::Key(Key::Escape),
        TermEvent::Key(Key::Char('!')),
        TermEvent::Key(Key::Ctrl('-')),
        TermEvent::Key(Key::Ctrl('-')),
    ] {
        app.step(event, None).unwrap();
    }
    assert_eq!(app.next_action(), None);
    assert_eq!(app.composer().text(), "first\n\nsecond\n\ndraft");
}

#[test]
fn undo_evicts_old_large_edits_and_cannot_cross_an_oversized_edit() {
    let mut c = Composer::default();
    let n = 768 * 1024;
    for s in ["a", "b", "c"] {
        c.paste(&s.repeat(n));
        c.key(Key::Ctrl('u'));
    }
    for (prefix, len) in [("c", n), ("", 0), ("b", n), ("", 0)] {
        assert!(c.key(Key::Ctrl('z')));
        assert_eq!(c.text().len(), len);
        assert!(c.text().starts_with(prefix));
    }
    assert!(!c.key(Key::Ctrl('z')));

    for _ in 0..3 {
        c.paste(&"x".repeat(n));
    }
    c.key(Key::Ctrl('u'));
    assert!(!c.key(Key::Ctrl('z')));
    assert_eq!(c.text(), "");
}
