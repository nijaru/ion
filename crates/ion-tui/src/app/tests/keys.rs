use ion_core::TurnId;

use crate::{Action, Decoder, Intent, Key, TermEvent, TuiApp};

fn feed(app: &mut TuiApp, bytes: &[u8]) {
    let mut decoder = Decoder::default();
    for byte in bytes {
        for event in decoder.feed(&[*byte]) {
            app.step(event, None).unwrap();
        }
    }
}

#[test]
fn model_keys_keep_draft_and_distinguish_directions() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"original\x0c");
    assert_eq!(app.composer.text(), "original");
    assert_eq!(app.menu.as_ref().unwrap().query, "");
    app.key(Key::Escape);
    for (bytes, backward) in [
        (b"\x10".as_slice(), false),
        (b"\x1b[112;5u", false),
        (b"\x1b[112:80;6u", true),
        (b"\x1b[112;3u", true),
        (b"\x1bp", true),
    ] {
        feed(&mut app, bytes);
        assert_eq!(app.next_action(), Some(Action::CycleModel { backward }));
        assert_eq!(app.composer.text(), "original");
    }
    app.composer.clear();
    feed(&mut app, b"/model qwen\r");
    assert_eq!(app.menu.as_ref().unwrap().query, "qwen");
    assert!(app.composer.text().is_empty());
}

#[test]
fn ctrl_b_f_d_move_and_delete_graphemes_without_exiting_busy() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, "a👩‍💻z\x02\x02\x06\x02\x04".as_bytes());
    assert_eq!(app.composer.text(), "az");
    assert_eq!(app.composer.caret(), 1);
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\x06\x04");
    assert_eq!(app.composer.text(), "az");
    assert_eq!(app.next_action(), None);
    app.composer.clear();
    let turn = TurnId(1);
    app.activate(turn);
    feed(&mut app, b"\x04");
    assert_eq!(app.next_action(), None);
    app.settle(turn);
    feed(&mut app, b"\x04");
    assert_eq!(app.next_action(), Some(Action::Exit));

    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"first\r\x04");
    assert!(matches!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            ..
        })
    ));
    feed(&mut app, b"\x04");
    assert_eq!(app.next_action(), None);
}

#[test]
fn alt_up_restores_local_queues_without_touching_in_flight_work() {
    for bytes in [
        b"\x1b[1;3A".as_slice(),
        b"\x1b[57352;3u",
        b"\x1b\x1b[A",
        b"\x1b\x1bOA",
    ] {
        let mut app = TuiApp::new(80, 24);
        let turn = TurnId(1);
        app.activate(turn);
        app.queue_prompt("steer".into(), false);
        app.queue_prompt("follow-up".into(), true);
        app.composer.insert("draft");
        feed(&mut app, bytes);
        assert_eq!(app.composer.text(), "steer\n\nfollow-up\n\ndraft");
        assert_eq!(app.active, Some(turn));
        assert!(app.follow_ups.is_empty());
        assert_eq!(app.next_action(), None);
    }
    let mut app = TuiApp::new(80, 24);
    app.queue_prompt("first".into(), false);
    assert!(app.next_action().is_some());
    app.queue_prompt("pending steer".into(), false);
    app.queue_prompt("follow-up".into(), true);
    app.step(TermEvent::Key(Key::AltUp), None).unwrap();
    assert_eq!(app.composer.text(), "pending steer\n\nfollow-up");
    assert!(app.pending_steers.is_empty());
    assert!(app.next_action().is_none());
}
