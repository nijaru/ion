#![allow(clippy::unwrap_used)]

use std::{collections::VecDeque, time::Instant};

use ion_tui::{Composer, Decoder, Frame, Key, ShadowDiff, Style, TermEvent, TuiApp};

#[test]
fn incomplete_and_oversized_csi_recover_without_inserting_parameters() {
    let mut dec = Decoder::default();
    assert!(dec.feed(b"\x1b").is_empty());
    assert_eq!(dec.feed(b"[A"), [TermEvent::Key(Key::Up)]);
    assert!(dec.feed(b"\x1b[13;").is_empty());
    assert_eq!(dec.expire_escape(), None);
    assert_eq!(dec.feed(b"x"), [TermEvent::Key(Key::Char('x'))]);
    assert!(
        dec.feed(format!("\x1b[{}", "0".repeat(100)).as_bytes())
            .is_empty()
    );
    assert_eq!(dec.feed(b"12uY"), [TermEvent::Key(Key::Char('Y'))]);
    assert_eq!(dec.feed(b"\x1b[1\x03"), [TermEvent::Key(Key::Ctrl('c'))]);
}

#[test]
fn end_owns_the_current_soft_wrapped_row() {
    let mut c = Composer::default();
    c.set_wrap_width(3);
    c.insert("abcdefghi");
    c.key(Key::Home);
    c.key(Key::Up);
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
