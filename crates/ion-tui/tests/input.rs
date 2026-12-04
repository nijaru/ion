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
    for abort in [b"\x03".as_slice(), b"\x1b[99;5u"] {
        let mut dec = Decoder::default();
        assert!(dec.feed(b"\x1b[200~\nfirst\x1b").is_empty());
        assert_eq!(dec.feed(abort), [TermEvent::PasteAborted]);
        assert_eq!(dec.feed(b"z"), [TermEvent::Key(Key::Char('z'))]);
    }
}

#[test]
fn sgr_mouse_ignores_clicks_releases_motion_and_horizontal_wheel() {
    let mut dec = Decoder::default();
    assert!(dec.feed(b"\x1b[<64;1;").is_empty());
    assert_eq!(dec.expire_escape(), None);
    assert_eq!(
        dec.feed(b"2M\x1b[<65;1;2M\x1b[<0;1;2M\x1b[<64;1;2m\x1b[<96;1;2M\x1b[<66;1;2Mx"),
        [
            TermEvent::MouseWheel(-1),
            TermEvent::MouseWheel(1),
            TermEvent::Key(Key::Char('x')),
        ]
    );
}

#[test]
fn tabs_render_as_spaces_not_replacement() {
    let mut app = TuiApp::new(8, 8);
    let mut out = ShadowDiff::new(Vec::new());
    let mut events = VecDeque::from([TermEvent::Paste("a\tb\tz".into())]);
    app.pump(&mut events, Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let text: String = frame.cells()[48..].iter().map(|c| c.ch).collect();
    assert_eq!(text, "› a   b   z     ");
    assert_eq!(frame.cursor(), Some((3, 7)));
    assert_eq!(app.composer().text(), "a\tb\tz");
}

#[test]
fn draft_recall_is_bounded_by_count_and_bytes() {
    let mut c = Composer::default();
    c.set_wrap_width(512);
    for i in 0..205 {
        c.remember(format!("entry {i}"));
    }
    for _ in 0..205 {
        c.key(Key::Up);
    }
    assert_eq!(c.text(), "entry 5");

    let mut c = Composer::default();
    c.set_wrap_width(512);
    c.remember("old".into());
    c.remember("a".repeat(256 * 1024));
    c.remember("b".repeat(256 * 1024));
    c.remember("z".repeat(512 * 1024 + 1));
    c.key(Key::Up);
    assert!(c.text().starts_with('b'));
    c.key(Key::Up);
    assert!(c.text().starts_with('a'));
    c.remember("new".into());
    assert!(c.text().starts_with('a'));
    c.key(Key::Up);
    assert_eq!(c.text(), "new");
}
