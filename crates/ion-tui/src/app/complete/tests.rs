use std::{cell::Cell, time::Instant};

use ion_core::TurnId;

use super::*;
use crate::{Action, Decoder, Intent, Mode, ShadowDiff, TermEvent};

fn feed(app: &mut TuiApp, host: &impl TuiHost, bytes: &[u8]) {
    let mut dec = Decoder::default();
    let mut events = dec.feed(bytes);
    if let Some(event) = dec.expire_escape() {
        events.push(event);
    }
    app.input(&mut events.into(), host).unwrap();
}

#[test]
fn slash_filters_paints_completes_and_executes() {
    let mut app = TuiApp::new(80, 24);
    app.composer.remember("old prompt".into()).unwrap();

    feed(&mut app, &(), b"/");
    assert_eq!(app.complete.len(), 6);
    feed(&mut app, &(), b"m\x1b[A\x1b[B");
    assert_eq!(app.composer.text(), "/m");
    assert_eq!(app.complete.len(), 1);

    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let row = &frame.cells()[19 * 80..20 * 80];
    let text: String = row.iter().map(|c| c.ch).collect();
    assert!(text.starts_with("› /model     Switch active model route"));
    assert_eq!(row[2].style.fg, Some(Color::Cyan));
    assert!(row[2].style.bold);
    assert!(row[13].style.dim);

    feed(&mut app, &(), b"\t");
    assert_eq!(app.composer.text(), "/model");
    assert_eq!(app.next_action(), None);
    feed(&mut app, &(), b"\r");
    assert_eq!(app.next_action(), Some(Action::Models));

    feed(&mut app, &(), b"/th\x1b[9u");
    assert_eq!(app.composer.text(), "/thinking ");
    assert_eq!(app.complete.len(), 0);
    feed(&mut app, &(), b"high\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Think(Some(ion_wire::Effort::High)))
    );

    feed(&mut app, &(), b"/co\r");
    assert_eq!(app.next_action(), Some(Action::Compact(None)));
    feed(&mut app, &(), b"//model");
    assert_eq!(app.complete.len(), 0);
    feed(&mut app, &(), b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/model".into()
        })
    );
}

#[test]
fn hidden_popup_keys_fall_through_even_before_resize_paints() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        let mut out = ShadowDiff::new(Vec::new());
        feed(&mut app, &(), b"/m");
        app.render(Instant::now(), &mut out).unwrap();
        app.step(TermEvent::Resize(80, 4), None).unwrap();

        feed(&mut app, &(), b"\t\x1b[A");
        assert_eq!(app.composer.text(), "/m");
        assert_eq!(app.composer.caret(), 0);
        feed(&mut app, &(), b"\x1b[B");
        assert_eq!(app.composer.caret(), 2);
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        assert_eq!(frame.cursor(), Some((4, 1)));
        assert!(row(frame, 0).starts_with('─'));
        assert!(row(frame, 1).starts_with("› /m "));
        assert!(row(frame, 3).starts_with("Ctrl+O details"));

        feed(&mut app, &(), b"\r");
        assert_eq!(app.next_action(), None);
        assert!(
            app.status
                .as_deref()
                .unwrap()
                .starts_with("Unknown command")
        );
    }
}

#[test]
fn partial_popup_scrolls_selection_without_filling_inline_dock() {
    let mut app = TuiApp::new(80, 7);
    let mut out = ShadowDiff::new(Vec::new());
    app.status = Some("no spare status row".into());
    feed(&mut app, &(), b"/");
    app.render(Instant::now(), &mut out).unwrap();
    assert_eq!(app.dock, 6);
    let frame = out.shadow().unwrap();
    assert!(row(frame, 1).starts_with("› /model"));
    assert!(row(frame, 2).starts_with("  /thinking"));
    assert!(row(frame, 3).starts_with('─'));

    feed(&mut app, &(), b"\x1b[B\x1b[B");
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    assert!(row(frame, 1).starts_with("  /thinking"));
    assert!(row(frame, 2).starts_with("› /compact"));
    feed(&mut app, &(), b"\r");
    assert_eq!(app.next_action(), Some(Action::Compact(None)));
}

fn row(frame: &Frame, y: usize) -> String {
    let w = usize::from(frame.size().0);
    frame.cells()[y * w..(y + 1) * w]
        .iter()
        .map(|c| c.ch)
        .collect()
}

#[test]
fn slash_dismissal_preserves_the_draft_and_active_turn() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.admitted(turn);
    feed(&mut app, &(), b"/m\x1b");
    assert_eq!(app.composer.text(), "/m");
    assert_eq!(app.complete.len(), 0);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.active, Some(turn));
    feed(&mut app, &(), b"o");
    assert_eq!(app.complete.len(), 1);
}

#[derive(Default)]
struct Host(Cell<usize>);

impl TuiHost for Host {
    fn workspace_files(&self) -> Vec<String> {
        self.0.set(self.0.get() + 1);
        [
            "x/qfzz",
            "src/Run.rs",
            "run/tool.rs",
            "a/prerun.txt",
            "r/u/n.rs",
            "src/lib.rs",
        ]
        .map(str::to_owned)
        .into()
    }
}

#[test]
fn file_ranking_prefers_basename_path_substring_then_subsequence() {
    let paths = ["src/Run.rs", "run/tool.rs", "a/prerun.txt", "r/u/n.rs"];
    let scores = paths.map(|path| score(path, "run").unwrap());
    assert!(scores.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(score("src/lib.rs", "run"), None);
}

#[test]
fn file_completes_mid_buffer_and_reuses_the_workspace_scan() {
    let host = Host::default();
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, &host, b"see @RUxyz tail");
    assert_eq!(host.0.get(), 1);
    assert_eq!(app.complete.len(), 0);
    for _ in 0..8 {
        feed(&mut app, &host, b"\x1b[D");
    }
    assert_eq!(app.composer.caret(), 7);
    assert_eq!(app.complete.len(), 4);
    feed(&mut app, &host, b"\x1b[B\t");
    assert_eq!(app.composer.text(), "see @run/tool.rs tail");
    assert_eq!(app.composer.caret(), "see @run/tool.rs ".len());
    assert_eq!(host.0.get(), 1);

    app.composer.take();
    app.admitted(TurnId(1));
    feed(&mut app, &host, b"@ru\x1b");
    assert_eq!(app.complete.len(), 0);
    assert_eq!(app.composer.text(), "@ru");
    assert_eq!(app.next_action(), None);
    feed(&mut app, &host, b"n\r");
    assert_eq!(app.composer.text(), "@src/Run.rs ");
    assert_eq!(app.next_action(), None);
    assert_eq!(host.0.get(), 1);
}

#[test]
fn pasted_at_reference_submits_on_enter_without_autocomplete_hijack() {
    let host = Host::default();
    let mut app = TuiApp::new(80, 24);
    let mut events = std::collections::VecDeque::from([
        crate::TermEvent::Paste("inspect @src/Run.rs".into()),
        crate::TermEvent::Key(Key::Enter),
    ]);
    app.input(&mut events, &host).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "inspect @src/Run.rs".into(),
        })
    );
}
