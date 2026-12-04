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
