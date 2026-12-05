#![allow(clippy::unwrap_used)]

use ion_core::{LiveTail, Seq, TurnId};

use super::TuiApp;
use crate::{Key, TermEvent};

#[test]
fn lag_preserves_draft_and_rejects_live_from_before_replay() {
    let mut app = TuiApp::new(40, 10);
    app.step(TermEvent::Key(Key::Char('x')), None).unwrap();
    app.activate(TurnId(1));
    app.live(TurnId(1), Seq(1), tail("before recovery"));
    app.notice(ion_runtime::Notice::Lagged { dropped: 300 })
        .unwrap();
    assert_eq!(app.composer().text(), "x");
    assert_eq!(app.transcript.live().text, "");

    app.settle(TurnId(1));
    app.activate(TurnId(2));
    app.live(TurnId(2), Seq(5), tail("recovered"));
    app.live(TurnId(2), Seq(4), tail("old revision"));
    app.live(TurnId(1), Seq(5), tail("old turn"));
    assert_eq!(app.transcript.live().text, "recovered");
    assert_eq!(app.live_stamp, Some((TurnId(2), Seq(5))));
}

fn tail(s: &str) -> LiveTail {
    LiveTail {
        text: s.into(),
        ..LiveTail::default()
    }
}

fn key(app: &mut TuiApp, key: Key) {
    app.step(TermEvent::Key(key), None).unwrap();
}

#[test]
fn idle_ctrl_c_clears_draft_before_exit() {
    let mut app = TuiApp::new(80, 24);
    app.composer.insert("draft");
    key(&mut app, Key::Ctrl('c'));
    assert!(app.composer.text().is_empty());
    assert_eq!(
        app.status.as_deref(),
        Some("Cleared draft (Ctrl-C again to exit)")
    );
    assert_eq!(app.next_action(), None);
    key(&mut app, Key::Ctrl('c'));
    assert_eq!(app.next_action(), Some(crate::Action::Exit));
}

#[test]
fn local_slash_quit_does_not_submit() {
    for cmd in ["/quit", "/exit"] {
        let mut app = TuiApp::new(80, 24);
        app.composer.insert(cmd);
        key(&mut app, Key::Enter);
        assert_eq!(app.next_action(), Some(crate::Action::Exit));
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn local_slash_clear_resets_draft_and_status() {
    let mut app = TuiApp::new(80, 24);
    app.status = Some("previous".into());
    app.composer.insert("/clear");
    key(&mut app, Key::Enter);
    assert_eq!(app.composer.text(), "");
    assert_eq!(app.status, None);
    assert_eq!(app.next_action(), None);
}

#[test]
fn escape_in_history_restores_the_previous_mode_without_interrupting() {
    for mode in [crate::Mode::Inline, crate::Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        app.activate(TurnId(1));
        key(&mut app, Key::Ctrl('o'));
        assert_eq!(app.mode(), crate::Mode::Viewer);
        key(&mut app, Key::Escape);
        assert_eq!(app.mode(), mode);
        assert_eq!(app.next_action(), None);
        assert_eq!(app.active, Some(TurnId(1)));
        key(&mut app, Key::Escape);
        assert_eq!(app.next_action(), Some(crate::Action::Interrupt));
    }
}

#[test]
fn sgr_mouse_wheel_scrolls_viewer() {
    use crate::{Decoder, Mode};
    use ion_core::{Entry, Record, WallMs};
    use ion_wire::{ContentPart, Message, Role};

    for mode in [Mode::Viewer, Mode::Fullscreen] {
        let mut app = TuiApp::new(24, 8);
        app.set_mode(mode);
        app.committed(
            &Record {
                seq: Seq(1),
                entry: Entry::TurnStarted {
                    turn: TurnId(1),
                    key: None,
                    wall_ms: WallMs(0),
                    input: Message {
                        role: Role::User,
                        parts: vec![ContentPart::Text("row\n".repeat(20))],
                    },
                },
            },
            true,
        );
        let mut dec = Decoder::default();
        for event in dec.feed(b"\x1b[<64;5;5M") {
            app.step(event, None).unwrap();
        }
        assert!(app.viewport.anchor().is_some());
        for event in dec.feed(b"\x1b[<65;5;5M") {
            app.step(event, None).unwrap();
        }
        assert!(app.viewport.anchor().is_none());
        assert!(app.composer.text().is_empty());
    }
}
