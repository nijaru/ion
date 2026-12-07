#![allow(clippy::unwrap_used)]

use ion_core::{LiveTail, Seq, TurnId};

use super::{TuiApp, turns::Admission};
use crate::{Action, Decoder, Intent, Key, TermEvent, ToolDisplay};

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
fn live_scroll_anchor_survives_commit_and_ctrl_end_resumes_following() {
    use ion_core::{AttemptId, Entry, Record, WallMs};
    use ion_runtime::Notice;
    use ion_wire::{ContentPart, Message, Role, StopReason};

    use crate::{Decoder, Mode, Paint, view::Anchor};

    for (mode, end) in [
        (Mode::Viewer, b"\x1b[1;5F".as_slice()),
        (Mode::Viewer, b"\x1b[4;5~"),
        (Mode::Fullscreen, b"\x1b[57357;5u"),
    ] {
        let mut app = TuiApp::new(25, 7);
        app.set_mode(mode);
        let turn = TurnId(1);
        app.notice(Notice::Committed(Record {
            seq: Seq(1),
            entry: Entry::TurnStarted {
                origin: Default::default(),
                turn,
                key: None,
                wall_ms: WallMs(0),
                input: Message {
                    role: Role::User,
                    parts: vec![ContentPart::Text("prompt".into())],
                },
            },
        }))
        .unwrap();
        let reasoning = "thought 0\nthought 1";
        let text = (0..20)
            .map(|i| format!("stream row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.notice(Notice::Live {
            rev: Seq(1),
            turn: Some(turn),
            tail: LiveTail {
                reasoning: reasoning.into(),
                ..tail(&text)
            },
        })
        .unwrap();
        app.update_live(Paint::Stream);
        for (bytes, prompt) in [
            (b"\x1b[1;5A".as_slice(), false),
            (b"\x1b[57352;6u", true),
            (b"\x1b[1;6B", false),
        ] {
            for event in Decoder::default().feed(bytes) {
                app.step(event, None).unwrap();
            }
            if prompt {
                assert!(
                    matches!(app.viewport.anchor(), Some(Anchor::Item { id, .. }) if id.seq == Seq(1))
                );
            } else {
                assert_eq!(app.viewport.anchor(), Some(Anchor::LiveTail { row: 0 }));
            }
        }
        key(&mut app, Key::CtrlEnd);
        key(&mut app, Key::PageUp);
        assert!(matches!(
            app.viewport.anchor(),
            Some(Anchor::LiveTail { .. })
        ));
        let first = |app: &mut TuiApp| {
            app.viewport
                .set_geometry(24, true, app.thinking, ToolDisplay::default());
            app.viewport
                .render(app.transcript.items(), app.live_rows.slices(), 1, None)
        };
        let at = first(&mut app);
        app.notice(Notice::Committed(Record {
            seq: Seq(2),
            entry: Entry::AssistantCommitted {
                turn,
                attempt: AttemptId(1),
                input_rev: Seq(1),
                msg: Message {
                    role: Role::Assistant,
                    parts: vec![
                        ContentPart::Reasoning {
                            text: reasoning.into(),
                            sig: None,
                            source: None,
                        },
                        ContentPart::Text(text),
                    ],
                },
                stop: StopReason::EndTurn,
                usage: None,
                response_id: None,
            },
        }))
        .unwrap();
        assert!(matches!(app.viewport.anchor(), Some(Anchor::Item { id, .. }) if id.seq == Seq(2)));
        assert_eq!(first(&mut app), at);
        if mode == Mode::Fullscreen {
            app.composer.insert("draft");
            key(&mut app, Key::Home);
            key(&mut app, Key::End);
            key(&mut app, Key::Char('!'));
            assert_eq!(app.composer.text(), "draft!");
            assert!(!app.viewport.follow_tail());
        }
        for event in Decoder::default().feed(end) {
            app.step(event, None).unwrap();
        }
        assert!(app.viewport.follow_tail());
    }
}

#[test]
fn an_aborted_stream_keeps_a_committed_anchor() {
    use ion_core::{AttemptId, Entry, Record, WallMs};
    use ion_runtime::Notice;
    use ion_wire::{ContentPart, Message, Role};

    let turn = TurnId(1);
    let mut app = TuiApp::new(25, 7);
    app.set_mode(crate::Mode::Viewer);
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::TurnStarted {
            origin: Default::default(),
            turn,
            key: None,
            wall_ms: WallMs(0),
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("prompt".into())],
            },
        },
    }))
    .unwrap();
    app.notice(Notice::Live {
        rev: Seq(1),
        turn: Some(turn),
        tail: tail(&"row\n".repeat(20)),
    })
    .unwrap();
    app.update_live(crate::Paint::Stream);
    key(&mut app, Key::PageUp);
    app.notice(Notice::Committed(Record {
        seq: Seq(2),
        entry: Entry::ModelAborted {
            turn,
            attempt: AttemptId(1),
        },
    }))
    .unwrap();
    app.notice(Notice::Committed(Record {
        seq: Seq(3),
        entry: Entry::TurnEnded {
            turn,
            outcome: ion_core::TurnOutcome::Stopped,
            wall_ms: WallMs(1),
        },
    }))
    .unwrap();
    assert!(
        matches!(app.viewport.anchor(), Some(crate::view::Anchor::Item { id, .. }) if id.seq == Seq(3))
    );
    assert!(app.transcript.live().text.is_empty());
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

fn burst(app: &mut TuiApp, bytes: &[u8]) {
    let mut dec = Decoder::default();
    let mut events = dec.feed(bytes);
    events.extend(dec.expire_escape());
    let mut events = events.into();
    app.input(&mut events).unwrap();
    assert!(events.is_empty());
}

fn submit(intent: Intent, text: &str) -> Action {
    Action::Submit {
        intent,
        text: text.into(),
    }
}

#[test]
fn start_burst_queues_follow_up_until_settlement() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"first\rsecond\x1b[13;3u");
    assert!(app.starting == Admission::Queued);
    assert_eq!(app.next_action(), Some(submit(Intent::Start, "first")));
    assert_eq!(app.next_action(), None);
    let turn = TurnId(3);
    app.admitted(turn);
    assert!(app.starting == Admission::Idle);
    assert_eq!(app.next_action(), None);
    app.settle(turn);
    assert_eq!(app.next_action(), Some(submit(Intent::FollowUp, "second")));
}

#[test]
fn start_burst_binds_enter_to_the_admitted_turn() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"first\rsecond\r");
    assert_eq!(app.next_action(), Some(submit(Intent::Start, "first")));
    assert_eq!(app.next_action(), None);
    burst(&mut app, b"third\r");
    assert_eq!(app.next_action(), None);
    let turn = TurnId(7);
    app.admitted(turn);
    assert_eq!(
        app.next_action(),
        Some(submit(Intent::Steer(turn), "second"))
    );
    app.settle(turn);
    assert_eq!(app.next_action(), Some(submit(Intent::FollowUp, "third")));
}

#[test]
fn unsent_steers_count_as_queued_until_dispatch_or_recall() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(7);
    app.activate(turn);
    burst(&mut app, b"first\rsecond\rthird\r");
    assert_eq!(app.queued(), 3);
    assert!(app.transcript.items().is_empty());
    assert_eq!(
        app.next_action(),
        Some(submit(Intent::Steer(turn), "first"))
    );
    assert_eq!(app.queued(), 2);
    key(&mut app, Key::AltUp);
    assert_eq!(app.composer.text(), "second\n\nthird");
    assert_eq!(app.queued(), 0);
    assert_eq!(app.next_action(), None);
}

#[test]
fn start_burst_escape_cancels_unsent_admission_without_losing_text() {
    for (bytes, draft) in [
        (b"first\r\x1b".as_slice(), "first"),
        (
            b"first\rsecond\rthird\x1b[13;3udraft\x1b",
            "first\n\nsecond\n\nthird\n\ndraft",
        ),
    ] {
        let mut app = TuiApp::new(80, 24);
        burst(&mut app, bytes);
        assert_eq!(app.next_action(), None);
        assert!(app.starting == Admission::Idle);
        assert!(!app.stopping());
        assert_eq!(app.composer.text(), draft);
    }
}

#[test]
fn in_flight_start_can_be_interrupted_before_its_receipt() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"first\rsecond\r");
    assert_eq!(app.next_action(), Some(submit(Intent::Start, "first")));
    assert!(app.active.is_none());
    key(&mut app, Key::Escape);
    assert!(app.stopping());
    let turn = TurnId(11);
    app.admitted(turn);
    assert_eq!(app.next_action(), Some(Action::Interrupt));
    app.settle(turn);
    assert!(app.stopping());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.restore_queue(), "Stopped — queued prompt restored");
    assert_eq!(app.composer.text(), "second");
}

#[test]
fn failed_resume_restores_steers_without_guessing_a_turn() {
    let mut app = TuiApp::new(80, 24);
    app.passive = true;
    burst(&mut app, b"/recover\rqueued\rdraft");
    assert_eq!(app.next_action(), Some(Action::Resume));
    assert_eq!(app.next_action(), None);
    app.admission_failed();
    assert!(app.starting == Admission::Idle);
    assert_eq!(app.composer.text(), "queued\n\ndraft");
    assert_eq!(app.next_action(), None);
}

#[test]
fn resume_picks_sessions_even_if_recovery_is_available() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"/recover\r");
    assert_eq!(app.status.as_deref(), Some("No paused turn to recover"));
    assert_eq!(app.next_action(), None);
    app.passive = true;
    burst(&mut app, b"/resume\r");
    let (folder, all) = app.sessions_request().unwrap();
    assert!(!all);
    key(&mut app, Key::Tab);
    let (all_folders, all) = app.sessions_request().unwrap();
    assert!(all && folder != all_folders);
    app.sessions_loaded(folder, Err("stale".into()));
    assert_eq!(app.sessions_request(), Some((all_folders, true)));
    app.sessions_loaded(
        all_folders,
        Ok(vec![crate::PickerRow {
            id: crate::SessionTarget {
                path: "/sessions/saved.db".into(),
                id: ion_core::SessionId("saved".into()),
            },
            label: "Other folder".into(),
            available: true,
        }]),
    );
    assert_eq!(app.menu.as_ref().unwrap().title(), "Sessions · all (1/1)");
    assert_eq!(app.next_action(), None);
    key(&mut app, Key::Escape);
    burst(&mut app, b"/recover\r");
    assert_eq!(app.next_action(), Some(Action::Resume));
}

#[test]
fn session_filter_selects_the_top_match_and_requires_its_paint() {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    let rows: Vec<_> = ["first", "second"]
        .map(|name| crate::PickerRow {
            id: crate::SessionTarget {
                path: format!("/logs/{name}.db").into(),
                id: ion_core::SessionId(format!("shared-{name}")),
            },
            label: "Same title".into(),
            available: true,
        })
        .into();
    let expected = rows[0].id.clone();
    app.sessions_loaded(token, Ok(rows));
    key(&mut app, Key::Down);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    burst(&mut app, b"shared-");
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.menu.as_ref().unwrap().picker.position(), Some((1, 2)));
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Up);
    app.menu.as_mut().unwrap().paste("\x07");
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), Some(Action::Switch(expected)));
}

#[test]
fn local_slash_quit_does_not_submit() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"/quit\r");
    assert_eq!(app.next_action(), Some(Action::Exit));
    assert_eq!(app.next_action(), None);
}

#[test]
fn local_slash_new_resets_draft_and_status() {
    let mut app = TuiApp::new(80, 24);
    app.status = Some("previous".into());
    app.composer.insert("/new");
    key(&mut app, Key::Enter);
    assert_eq!(app.composer.text(), "");
    assert_eq!(app.status, None);
    assert_eq!(app.next_action(), Some(crate::Action::New));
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
fn ctrl_c_closes_history_without_touching_draft_or_turn() {
    for active in [None, Some(TurnId(1))] {
        let mut app = TuiApp::new(80, 24);
        if let Some(turn) = active {
            app.activate(turn);
        }
        app.composer.insert("unsent draft");
        key(&mut app, Key::Left);
        let caret = app.composer.caret();
        key(&mut app, Key::Ctrl('o'));
        key(&mut app, Key::Ctrl('c'));
        assert_eq!(app.mode(), crate::Mode::Inline);
        assert_eq!(app.composer.text(), "unsent draft");
        assert_eq!(app.composer.caret(), caret);
        assert_eq!(app.active, active);
        assert_eq!(app.next_action(), None);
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
                    origin: Default::default(),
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
            &(),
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

#[tokio::test]
async fn startup_identity_is_published_once_and_footer_owns_model_and_workspace() {
    use ion_runtime::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_wire::Effort;

    let session = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("desktop".into()),
            model: ModelId("qwen4-35b-a3b".into()),
        },
    )
    .effort(Effort::High)
    .cwd(env!("CARGO_MANIFEST_DIR"))
    .context_window(262_000)
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let mut app = TuiApp::new(80, 24);
    app.footer = super::footer::Footer::read(&session, &(), false)
        .await
        .unwrap();
    let now = std::time::Instant::now();
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(now, &mut out).unwrap();
    assert_eq!(24 - app.dock_layout().live.start, 5);
    let frame = out.shadow().unwrap();
    assert_eq!(frame.cursor(), Some((2, 21)));
    let row: String = frame.cells().iter().skip(23 * 80).map(|c| c.ch).collect();
    assert!(row.starts_with("ion-tui"), "{row}");
    assert!(row.ends_with("qwen4-35b-a3b · high"), "{row}");
    assert!(row.contains(" · ephemeral"));
    assert!(row.contains("0/262k · ephemeral"));
    assert!(!row.contains("/help") && !row.contains("desktop/"));
    app.render(now, &mut out).unwrap();
    let ansi = String::from_utf8(out.into_inner()).unwrap();
    let rows: Vec<_> = ansi
        .split("\x1b[?25l\x1b[?7l\x1b[0m")
        .skip(1)
        .map(|s| s.split_once("\x1b[?7h").unwrap().0)
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    for text in ["ion", concat!(" v", env!("CARGO_PKG_VERSION"))] {
        assert!(rows[0].contains(text), "{rows:?}");
    }
    assert!(!rows[0].contains("qwen") && !rows[0].contains("ion-tui"));

    session.close().await.unwrap();
}

mod telemetry;

#[test]
fn slash_dispatch_stays_local_even_when_work_is_active() {
    use crate::Action;

    for active in [false, true] {
        let mut app = TuiApp::new(80, 24);
        if active {
            app.activate(TurnId(1));
        }
        app.composer.insert("/foo stuff");
        key(&mut app, Key::AltEnter);
        assert_eq!(
            app.status.as_deref(),
            Some("Unknown command \"/foo\". Type /help for commands.")
        );
        assert!(app.next_action().is_none());
        app.composer.insert("/help");
        key(&mut app, Key::Enter);
        assert!(
            app.menu
                .as_ref()
                .unwrap()
                .title()
                .starts_with("Keyboard shortcuts")
        );
        assert!(app.next_action().is_none());
        key(&mut app, Key::Escape);
        assert_eq!(app.active.is_some(), active);
        app.composer.insert("//literal");
        key(&mut app, Key::Enter);
        assert!(
            matches!(app.next_action(), Some(Action::Submit { text, .. }) if text == "/literal")
        );
        app.composer.insert("/quit");
        key(&mut app, Key::Enter);
        assert_eq!(app.next_action(), Some(Action::Exit));
    }
}

#[test]
fn working_ruler_leaves_tool_arguments_to_the_transcript() {
    let mut app = TuiApp::new(80, 24);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.activate(TurnId(1));
    app.live(
        TurnId(1),
        Seq(0),
        LiveTail {
            active_tools: vec![ion_core::ActiveTool::new("bash: python3 hello.py")],
            ..LiveTail::default()
        },
    );
    app.render(std::time::Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(all.contains("Working (0.0s · Esc to stop)"));
    assert_eq!(all.matches("python3 hello.py").count(), 1);
    assert!(all.contains("Tool · bash: python3 hello.py"));
    app.set_mode(crate::Mode::Viewer);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(all.contains("Tool · bash: python3 hello.py"));
    assert!(!all.contains("Working"));
    app.live(TurnId(1), Seq(0), LiveTail::default());
    app.update_live(crate::Paint::Stream);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(!all.contains("python3 hello.py"));
}

#[test]
fn history_finds_a_wrapped_running_tool_and_follows_when_it_finishes() {
    use crate::{Mode, Paint, view::Anchor};

    let mut app = TuiApp::new(24, 12);
    let turn = TurnId(1);
    app.activate(turn);
    app.set_mode(Mode::Viewer);
    app.live(
        turn,
        Seq(0),
        LiveTail {
            active_tools: vec![ion_core::ActiveTool::new("bash: echo 123456789")],
            ..LiveTail::default()
        },
    );
    app.update_live(Paint::Stream);
    key(&mut app, Key::CtrlShift('f'));
    for c in "123456789".chars() {
        key(&mut app, Key::Char(c));
    }
    key(&mut app, Key::Enter);
    assert!(matches!(
        app.viewport.anchor(),
        Some(Anchor::LiveTail { .. })
    ));
    app.live(turn, Seq(0), LiveTail::default());
    app.update_live(Paint::Stream);
    app.update_search();
    assert!(app.search.as_ref().unwrap().hit().is_none());
    assert!(app.viewport.follow_tail());
    app.live(turn, Seq(0), tail("streaming reply"));
    app.update_live(Paint::Stream);
    assert!(app.viewport.follow_tail());
}

#[test]
fn composer_rules_and_activity_only_animate_during_work() {
    use std::time::{Duration, Instant};

    use crate::{
        Mode, ShadowDiff,
        view::style::{ACCENT, DIM},
    };

    let now = Instant::now();
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(72, 12);
        app.set_mode(mode);
        let mut out = ShadowDiff::new(Vec::new());
        app.render(now, &mut out).unwrap();
        let frame = out.shadow().unwrap();
        for y in [8, 10] {
            assert!(
                frame.cells()[y * 72..(y + 1) * 72]
                    .iter()
                    .all(|c| c.ch == '─' && c.style == DIM)
            );
        }
        assert_eq!(frame.cells()[9 * 72].ch, '›');
        app.render(now, &mut out).unwrap();
        assert!(
            app.render(now + Duration::from_secs(1), &mut out)
                .unwrap()
                .is_none()
        );
        app.activate(TurnId(1));
        app.render(now, &mut out).unwrap();
        app.render(now + Duration::from_millis(2400), &mut out)
            .unwrap();
        let rule = &out.shadow().unwrap().cells()[8 * 72..9 * 72];
        let text: String = rule.iter().map(|c| c.ch).collect();
        assert!(text.starts_with("─── ⠼ Working (2.4s · Esc to stop) ─"));
        assert_eq!(rule[4].style, ACCENT);
        assert!(
            app.render(now + Duration::from_millis(2450), &mut out)
                .unwrap()
                .is_none()
        );
        app.set_compacting(true);
        app.follow_ups.push_back("next".into());
        app.render(now + Duration::from_secs(3), &mut out).unwrap();
        app.render(now + Duration::from_millis(4200), &mut out)
            .unwrap();
        let text: String = out.shadow().unwrap().cells()[8 * 72..9 * 72]
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(text.contains("⠹ Compacting context (1.2s · Esc to cancel) · 1 queued"));
        app.set_compacting(false);
        app.settle(TurnId(1));
        app.render(now + Duration::from_secs(5), &mut out).unwrap();
        assert!(
            app.render(now + Duration::from_secs(6), &mut out)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn ctrl_t_reveals_and_hides_literally_rendered_reasoning() {
    use crate::{Decoder, Paint, view::style::THINK};

    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.live(
        turn,
        Seq(0),
        LiveTail {
            reasoning: "**thought**".into(),
            ..LiveTail::default()
        },
    );
    app.update_live(Paint::Stream);
    assert!(app.live_rows.slices()[1].is_empty());
    assert!(app.activity_row(80).unwrap().text().contains("Thinking ("));
    let mut decoder = Decoder::default();
    for _ in 0..2 {
        for event in decoder.feed(b"\x14") {
            app.step(event, None).unwrap();
        }
        app.update_live(Paint::Immediate);
        if app.thinking {
            let row = &app.live_rows.slices()[1][0];
            assert_eq!(row.text(), "  │ **thought**");
            assert_eq!(row.spans[1].style, THINK);
            assert!(
                app.footer
                    .lines(80, 24, &app.usage, app.status_options, app.thinking, 0)[0]
                    .as_ref()
                    .is_some_and(|row| row.text() == "thinking")
            );
        } else {
            assert!(app.live_rows.slices()[1].is_empty());
        }
    }
    assert!(!app.thinking);
}
