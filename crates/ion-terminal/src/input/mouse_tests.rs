use super::tests::stream;
use super::*;

fn expect_mouse(
    event: Option<InputEvent>,
    kind: MouseKind,
    column: u16,
    row: u16,
    modifiers: Modifiers,
) {
    let Some(InputEvent::Mouse(mouse)) = event else {
        panic!("expected {kind:?}, got {event:?}");
    };
    assert_eq!(mouse.kind(), kind);
    assert_eq!((mouse.column(), mouse.row()), (column, row));
    assert_eq!(mouse.modifiers(), modifiers);
}

fn key(ch: char) -> InputEvent {
    InputEvent::Key(KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE))
}

#[tokio::test]
async fn sgr_reports_keep_kind_button_modifiers_and_cell_at_every_split() {
    use MouseKind::*;
    for (cb, final_byte, kind, modifiers) in [
        (0, 'M', Press(0), Modifiers::NONE),
        (5, 'M', Press(1), Modifiers::SHIFT),
        (10, 'M', Press(2), Modifiers::ALT),
        (32, 'M', Drag(0), Modifiers::NONE),
        (49, 'M', Drag(1), Modifiers::CONTROL),
        (
            62,
            'M',
            Drag(2),
            Modifiers::SHIFT | Modifiers::ALT | Modifiers::CONTROL,
        ),
        (0, 'm', Release(0), Modifiers::NONE),
        (2, 'm', Release(2), Modifiers::NONE),
        (7, 'm', Release(3), Modifiers::SHIFT),
        (35, 'm', Release(3), Modifiers::NONE),
        (35, 'M', Move, Modifiers::NONE),
        (64, 'M', ScrollUp, Modifiers::NONE),
        (73, 'M', ScrollDown, Modifiers::ALT),
        (66, 'M', ScrollLeft, Modifiers::NONE),
        (67, 'M', ScrollRight, Modifiers::NONE),
        (131, 'M', Press(131), Modifiers::NONE),
        (163, 'M', Drag(131), Modifiers::NONE),
        (131, 'm', Release(131), Modifiers::NONE),
    ] {
        let report = format!("\x1b[<{cb};65535;65534{final_byte}");
        for split in 0..=report.len() {
            let (_sender, chunks) = mpsc::channel(1);
            let mut input = stream(chunks);
            input.parse(&report.as_bytes()[..split], true);
            input.parse(&report.as_bytes()[split..], false);
            expect_mouse(input.pending.pop_front(), kind, 65534, 65533, modifiers);
            assert!(input.pending.is_empty(), "{report:?} at {split}");
        }
    }
}

#[tokio::test]
async fn selection_gesture_orders_mouse_keys_and_literal_paste() {
    let (sender, chunks) = mpsc::channel(4);
    let mut input = stream(chunks);
    // Pi's selection fixture uses a generic release after a left drag. Exercise
    // the real decoder with type-ahead, CSI-u, and a literal pasted copy too.
    for bytes in [
        b"a\x1b[<0;1;1M\x1b[<3".as_slice(),
        b"2;4;2M\x1b[99;5:3u\x1b[<3;4;2m\x1b[?1u",
        b"\x1b[200~\x1b[<0;1;1M\x1b[201~\x1b[99;5:2uz",
    ] {
        sender.send(Ok(bytes.to_vec())).await.unwrap();
    }
    drop(sender);
    assert_eq!(input.next().await.unwrap().unwrap(), key('a'));
    for (kind, column, row) in [
        (MouseKind::Press(0), 0, 0),
        (MouseKind::Drag(0), 3, 1),
        (MouseKind::Release(3), 3, 1),
    ] {
        expect_mouse(
            Some(input.next().await.unwrap().unwrap()),
            kind,
            column,
            row,
            Modifiers::NONE,
        );
    }
    assert_eq!(
        input.next().await.unwrap().unwrap(),
        InputEvent::Paste("\x1b[<0;1;1M".into())
    );
    assert_eq!(
        input.next().await.unwrap().unwrap(),
        InputEvent::Key(KeyEvent {
            repeat: true,
            ..KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL)
        })
    );
    assert_eq!(input.next().await.unwrap().unwrap(), key('z'));
    assert!(input.next().await.is_none());
}

#[tokio::test]
async fn malformed_sgr_is_not_replayed_and_preserves_following_input() {
    for report in [
        b"\x1b[<0;0;1M".as_slice(),
        b"\x1b[<0;1;0M",
        b"\x1b[<0;65536;1M",
        b"\x1b[<0;1;99999M",
        b"\x1b[<256;1;1M",
        b"\x1b[<192;1;1M",
        b"\x1b[<3;1;1M",
        b"\x1b[<64;1;1m",
        b"\x1b[<0;1M",
        b"\x1b[<;1;1M",
        b"\x1b[<0;+1;1M",
        b"\x1b[<0;1;1;1M",
        b"\x1b[<0;1;1~",
    ] {
        let (_sender, chunks) = mpsc::channel(1);
        let mut input = stream(chunks);
        input.parse(b"a", true);
        for &byte in report {
            input.parse(&[byte], true);
        }
        input.parse(b"\x1b[<64;3;4Mz", false);
        assert_eq!(input.pending.pop_front(), Some(key('a')), "{report:?}");
        expect_mouse(
            input.pending.pop_front(),
            MouseKind::ScrollUp,
            2,
            3,
            Modifiers::NONE,
        );
        assert_eq!(input.pending, [key('z')], "{report:?}");
    }
}

#[tokio::test]
async fn oversized_and_abandoned_sgr_discard_the_tail_without_decoding_it() {
    let (_sender, chunks) = mpsc::channel(1);
    let mut input = stream(chunks);
    input.parse(b"\x1b[<0;1;", true);
    input.parse(&[b'9'; 512], true);
    input.parse(b"123Mz", false);
    assert_eq!(
        input.pending,
        [
            InputEvent::Rejected(InputError::TerminalReplyTooLarge),
            key('z')
        ]
    );
    input.pending.clear();

    input.parse(b"\x1b[<0;1;", true);
    input.parse(&[], false); // Escape grace does not end report custody.
    assert!(input.pending.is_empty());
    input.parse(b"2M", false);
    expect_mouse(
        input.pending.pop_front(),
        MouseKind::Press(0),
        0,
        1,
        Modifiers::NONE,
    );

    input.parse(b"\x1b[<0;1;", true);
    let frames = input
        .replies
        .expire(tokio::time::Instant::now() + Duration::from_millis(101));
    input.parse_reply_frames(frames, false);
    input.parse(b"2Mz", false);
    assert_eq!(
        input.pending,
        [
            InputEvent::Rejected(InputError::IncompleteTerminalReply),
            key('z')
        ]
    );
}

#[tokio::test]
async fn sgr_boundaries_preserve_stop_and_do_not_join_partial_input() {
    let (_sender, chunks) = mpsc::channel(1);
    let mut input = stream(chunks);
    input.parse(b"\xc3\x1b[<0;1;1M\x1b[<0;2;", true);
    input.parse(b"\x03\x1b[<0;3;\r\nz", false);
    assert_eq!(
        input.pending.pop_front(),
        Some(InputEvent::Rejected(InputError::InvalidUtf8))
    );
    expect_mouse(
        input.pending.pop_front(),
        MouseKind::Press(0),
        0,
        0,
        Modifiers::NONE,
    );
    assert_eq!(
        input.pending,
        [
            InputEvent::Key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL)),
            InputEvent::Rejected(InputError::IncompleteTerminalReply),
            key('z'),
        ]
    );
}

#[tokio::test]
async fn paste_start_and_credential_handoff_end_partial_sgr_reports() {
    let (_sender, chunks) = mpsc::channel(1);
    let mut input = stream(chunks);
    input.parse(b"\x1b[<0;1;\x1b[200~2M\x1b[201~z", false);
    assert_eq!(input.pending, [InputEvent::Paste("2M".into()), key('z')]);

    input.parse(b"\x1b[<0;1;", true);
    input.discard_for_credentials().unwrap();
    input.parse(b"2Mz", false);
    assert_eq!(input.pending, [key('z')]);
}

#[test]
fn legacy_mouse_wheel_mapping_is_preserved() {
    use term_input::MouseButtons as Button;
    for (mouse_buttons, kind) in [
        (
            Button::VERT_WHEEL | Button::WHEEL_POSITIVE,
            MouseKind::ScrollUp,
        ),
        (Button::VERT_WHEEL, MouseKind::ScrollDown),
        (
            Button::HORZ_WHEEL | Button::WHEEL_POSITIVE,
            MouseKind::ScrollRight,
        ),
        (Button::HORZ_WHEEL, MouseKind::ScrollLeft),
    ] {
        expect_mouse(
            InputStream::decode(term_input::InputEvent::Mouse(term_input::MouseEvent {
                x: 3,
                y: 1,
                mouse_buttons,
                modifiers: term_input::Modifiers::ALT,
            })),
            kind,
            2,
            0,
            Modifiers::ALT,
        );
    }
}
