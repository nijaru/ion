#![allow(clippy::unwrap_used)]

use std::time::Instant;

use ion_core::TurnId;

use super::*;
use crate::{Key, Paint, ShadowDiff, TermEvent};

fn row(frame: &Frame, y: u16) -> String {
    let w = usize::from(frame.size().0);
    frame.cells()[usize::from(y) * w..(usize::from(y) + 1) * w]
        .iter()
        .map(|c| c.ch)
        .collect()
}

#[test]
fn both_composer_surfaces_use_the_same_dock_and_put_the_popup_below_the_draft() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(72, 18);
        app.set_mode(mode);
        app.step(TermEvent::Key(Key::Char('/')), None).unwrap();
        let layout = app.dock_layout();
        assert_eq!(layout.popup_len(), 6);
        if mode == Mode::Fullscreen {
            assert_eq!(app.history_height(), 8);
        } else {
            assert_eq!(layout.live.start, 8);
        }
        let mut out = ShadowDiff::new(Vec::new());
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        assert_eq!(frame.cursor(), Some((3, 9)));
        assert!(row(frame, 8).starts_with('─'));
        assert!(row(frame, 9).starts_with("› /"));
        assert!(row(frame, 10).starts_with('─'));
        assert!(row(frame, 11).starts_with("› /model"));
        assert!(row(frame, 17).starts_with("Ctrl+O details"));
        if mode == Mode::Inline {
            assert_eq!(app.dock, 10);
        }
    }
}

#[test]
fn activity_gives_up_the_hairline_and_timer_before_the_label_and_escape() {
    for (w, expected) in [(23, "⠋ Working · Esc to stop"), (13, "⠋ Working Esc")] {
        let mut app = TuiApp::new(w, 8);
        app.activate(TurnId(1));
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        assert_eq!(row(&frame, 4).trim_end(), expected);
    }
}

#[test]
fn composer_slice_marks_overflow_and_keeps_the_cursor_visible() {
    let mut app = TuiApp::new(30, 12);
    app.composer
        .insert("one\ntwo\nthree\nfour\nfive\nsix\nseven");
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert_eq!(frame.cursor(), Some((7, 9)));
    assert!(row(&frame, 3).ends_with('↑'));
    assert!(row(&frame, 4).starts_with("› two"));
    assert!(row(&frame, 10).ends_with('─'));
    for _ in 0..6 {
        app.composer.key(Key::Up);
    }
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 3).ends_with('─'));
    assert!(row(&frame, 4).starts_with("› one"));
    assert!(row(&frame, 10).ends_with('↓'));
}

#[test]
fn live_tail_and_notices_take_only_the_room_above_the_chrome() {
    use ion_core::{LiveTail, Seq};

    let mut app = TuiApp::new(80, 15);
    app.activate(TurnId(1));
    app.live(
        TurnId(1),
        Seq(0),
        LiveTail {
            text: (0..20)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            ..LiveTail::default()
        },
    );
    app.status = Some("notice".into());
    app.update_live(Paint::Stream);
    let layout = app.dock_layout();
    assert_eq!(layout.live, 4..10);
    let frame = app.frame(&layout);
    assert!(row(&frame, 9).contains("line 19"));
    assert!(row(&frame, 10).starts_with("notice"));
    app.set_mode(Mode::Fullscreen);
    let layout = app.dock_layout();
    assert_eq!(layout.live, 0..10);

    for mode in [Mode::Inline, Mode::Fullscreen] {
        app.set_mode(mode);
        for h in 1..=4 {
            app.resize(80, h);
            let layout = app.dock_layout();
            assert!(app.frame(&layout).cursor().is_some());
        }
    }
}

#[test]
fn streaming_reply_keeps_its_separator_when_committed() {
    use ion_core::{AttemptId, Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus};
    use ion_runtime::Notice;
    use ion_wire::{ContentPart, Message, Role, StopReason};

    for mode in [Mode::Inline, Mode::Fullscreen, Mode::Viewer] {
        let mut app = TuiApp::new(40, 12);
        app.set_mode(mode);
        let turn = TurnId(1);
        app.notice(Notice::Committed(Record {
            seq: Seq(1),
            entry: Entry::ToolResult {
                turn,
                occ: OccurrenceId {
                    seq: Seq(0),
                    idx: 0,
                },
                call_id: "run".into(),
                tool: "bash".into(),
                status: ToolStatus::Ok,
                model_view: "tool output".into(),
                artifact: None,
                images: Vec::new(),
            },
        }))
        .unwrap();
        let now = Instant::now();
        let mut out = ShadowDiff::new(Vec::new());
        app.render(now, &mut out).unwrap();
        app.live(
            turn,
            Seq(1),
            LiveTail {
                text: "Reply".into(),
                ..Default::default()
            },
        );
        app.update_live(Paint::Stream);
        let layout = app.dock_layout();
        if mode == Mode::Inline {
            assert_eq!(
                layout.inline_rows.iter().map(Row::text).collect::<Vec<_>>(),
                ["", "Reply"]
            );
        }
        let streamed = app.frame(&layout);
        let reply = layout
            .live
            .clone()
            .find(|&y| row(&streamed, y).trim_end() == "Reply")
            .unwrap();
        assert!(row(&streamed, reply - 1).trim().is_empty());
        if mode != Mode::Inline {
            assert!(row(&streamed, reply - 2).contains("tool output"));
        }

        app.notice(Notice::Committed(Record {
            seq: Seq(2),
            entry: Entry::AssistantCommitted {
                turn,
                attempt: AttemptId(1),
                input_rev: Seq(1),
                msg: Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::Text("Reply".into())],
                },
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            },
        }))
        .unwrap();
        app.render(now, &mut out).unwrap();
        if mode == Mode::Inline {
            let ansi = String::from_utf8(out.into_inner()).unwrap();
            let rows: Vec<_> = ansi
                .split("\x1b[?25l\x1b[?7l\x1b[0m")
                .skip(1)
                .map(|s| s.split_once("\x1b[?7h").unwrap().0)
                .collect();
            let [tool, blank, reply] = &rows[rows.len() - 3..] else {
                unreachable!()
            };
            assert!(tool.contains("tool output"), "{rows:?}");
            assert!(!blank.contains("Reply") && blank.is_ascii(), "{rows:?}");
            assert!(reply.contains("Reply"), "{rows:?}");
        } else {
            let frame = out.shadow().unwrap();
            for y in reply - 2..=reply {
                assert_eq!(row(frame, y), row(&streamed, y));
            }
        }
    }
}

#[test]
fn modal_picker_filters_isolates_paste_and_wheel_and_invalidates_paint_on_resize() {
    use crate::{Action, PickerRow};

    let mut app = TuiApp::new(60, 14);
    app.composer.insert("draft stays safe");
    app.open_menu(
        crate::app::commands::MenuKind::Model,
        vec![
            PickerRow {
                id: Choice::Model("alpha/one".into()),
                label: "alpha/one".into(),
                available: true,
            },
            PickerRow {
                id: Choice::Model("beta/two".into()),
                label: "beta/two".into(),
                available: true,
            },
        ],
        Some(Choice::Model("alpha/one".into())),
    );
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();

    // Resize invalidates the acknowledged paint so an immediate Enter cannot confirm stale layout.
    app.step(TermEvent::Resize(50, 14), None).unwrap();
    app.step(TermEvent::Key(Key::Enter), None).unwrap();
    assert_eq!(app.next_action(), None);
    assert!(app.menu.is_some());

    // Paste routes to the filter query, never mutating the hidden composer.
    app.step(TermEvent::Paste("beta".into()), None).unwrap();
    assert_eq!(app.composer.text(), "draft stays safe");
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    assert!(row(frame, 13).contains("Type to filter"));
    app.step(TermEvent::Key(Key::Enter), None).unwrap();
    assert_eq!(app.next_action(), Some(Action::Model("beta/two".into())));
    assert_eq!(app.composer.text(), "draft stays safe");
}
