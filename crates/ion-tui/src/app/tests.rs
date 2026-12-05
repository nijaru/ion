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
fn live_scroll_anchor_survives_commit_and_end_resumes_following() {
    use ion_core::{AttemptId, Entry, Record, WallMs};
    use ion_runtime::Notice;
    use ion_wire::{ContentPart, Message, Role, StopReason};

    use crate::{Decoder, Mode, Paint, view::Anchor};

    for (mode, end) in [
        (Mode::Viewer, b"\x1b[F".as_slice()),
        (Mode::Viewer, b"\x1b[4;5~"),
        (Mode::Fullscreen, b"\x1b[57357;5u"),
    ] {
        let mut app = TuiApp::new(25, 7);
        app.set_mode(mode);
        let turn = TurnId(1);
        app.notice(Notice::Committed(Record {
            seq: Seq(1),
            entry: Entry::TurnStarted {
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
        key(&mut app, Key::PageUp);
        assert!(matches!(
            app.viewport.anchor(),
            Some(Anchor::LiveTail { .. })
        ));
        let first = |app: &mut TuiApp| {
            app.viewport
                .set_geometry(24, true, app.thinking, ToolDisplay::Compact);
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
fn start_burst_escape_cancels_unsent_admission_without_losing_text() {
    for (bytes, draft) in [
        (b"first\r\x1b".as_slice(), "first"),
        (
            b"first\rsecond\rthird\x1b[13;3udraft\x03",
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
    for keypress in [Key::Escape, Key::Ctrl('c')] {
        let mut app = TuiApp::new(80, 24);
        burst(&mut app, b"first\rsecond\r");
        assert_eq!(app.next_action(), Some(submit(Intent::Start, "first")));
        assert!(app.active.is_none());
        key(&mut app, keypress);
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
}

#[test]
fn failed_resume_restores_steers_without_guessing_a_turn() {
    let mut app = TuiApp::new(80, 24);
    app.passive = true;
    burst(&mut app, b"/resume\rqueued\rdraft");
    assert_eq!(app.next_action(), Some(Action::Resume));
    assert_eq!(app.next_action(), None);
    app.admission_failed();
    assert!(app.starting == Admission::Idle);
    assert_eq!(app.composer.text(), "queued\n\ndraft");
    assert_eq!(app.next_action(), None);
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

#[tokio::test]
async fn startup_dock_is_four_rows_and_footer_fits_narrow_and_wide_terminals() {
    use ion_runtime::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_wire::{Effort, Usage};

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
    for w in [60, 120] {
        let mut app = TuiApp::new(w, 24);
        app.footer = super::footer::Footer::read(&session).await.unwrap();
        app.usage = Some(Usage {
            input: 36_000,
            output: 1000,
            ..Usage::default()
        });
        let mut out = crate::ShadowDiff::new(Vec::new());
        app.render(std::time::Instant::now(), &mut out).unwrap();
        assert_eq!(app.dock, 4);
        let frame = out.shadow().unwrap();
        assert_eq!(frame.cursor(), Some((2, 21)));
        let row: String = frame
            .cells()
            .iter()
            .skip(23 * usize::from(w))
            .map(|c| c.ch)
            .collect();
        assert!(
            row.starts_with("desktop/qwen4-35b-a3b · high · ctx 14% · ion-tui · ephemeral"),
            "{row}"
        );
        assert_eq!(row.contains("Ctrl+O details"), w == 120);
        app.notice(ion_runtime::Notice::ContextTokens(9000))
            .unwrap();
        assert!(
            app.footer
                .paint_line(w, app.usage, false)
                .contains("ctx ~3%")
        );
    }
    session.close().await.unwrap();
}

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
            app.status
                .as_ref()
                .unwrap()
                .contains("/compact [instructions]")
        );
        assert!(app.next_action().is_none());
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
fn active_tool_label_replaces_generic_working_status() {
    let mut app = TuiApp::new(80, 24);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.activate(TurnId(1));
    app.live(
        TurnId(1),
        Seq(0),
        LiveTail {
            active_tools: vec!["bash: python3 hello.py".into()],
            ..LiveTail::default()
        },
    );
    app.render(std::time::Instant::now(), &mut out).unwrap();
    assert_eq!(app.dock, 4);
    let frame = out.shadow().unwrap();
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(all.contains("bash python3 hello.py (0.0s · Esc to stop)"));
    assert!(!all.contains("Working"));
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
    assert!(app.live_rows.slices()[0].is_empty());
    assert!(app.activity_row(80).unwrap().text().contains("Thinking ("));
    let mut decoder = Decoder::default();
    for _ in 0..2 {
        for event in decoder.feed(b"\x14") {
            app.step(event, None).unwrap();
        }
        app.update_live(Paint::Immediate);
        if app.thinking {
            let row = &app.live_rows.slices()[0][0];
            assert_eq!(row.text(), "  │ **thought**");
            assert_eq!(row.spans[1].style, THINK);
            assert!(
                app.footer
                    .paint_line(80, None, true)
                    .contains("[thinking shown]")
            );
        } else {
            assert!(app.live_rows.slices()[0].is_empty());
        }
    }
    assert!(!app.thinking);
}

#[test]
fn tools_command_holds_and_publishes_one_group_then_restores_compact_rows() {
    use std::time::Instant;

    use ion_core::{Entry, OccurrenceId, Record, ToolStatus, TurnOutcome, WallMs};
    use ion_runtime::Notice;

    let mut app = TuiApp::new(80, 24);
    let mut out = crate::ShadowDiff::new(Vec::new());
    let now = Instant::now();
    app.render(now, &mut out).unwrap();
    burst(&mut app, b"/tools grouped\r");
    assert_eq!(app.tool_display, ToolDisplay::Grouped);
    assert_eq!(app.next_action(), None);

    let tool = |app: &mut TuiApp, turn, seq, name: &str| {
        app.notice(Notice::Committed(Record {
            seq: Seq(seq),
            entry: Entry::ToolResult {
                turn: TurnId(turn),
                occ: OccurrenceId {
                    seq: Seq(seq),
                    idx: 0,
                },
                call_id: seq.to_string(),
                tool: name.into(),
                status: ToolStatus::Ok,
                model_view: String::new(),
                artifact: None,
                images: vec![],
            },
        }))
        .unwrap();
    };
    tool(&mut app, 1, 1, "read");
    app.render(now, &mut out).unwrap();
    tool(&mut app, 1, 2, "write");
    app.render(now, &mut out).unwrap();
    let frame: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
    assert!(
        frame.contains("● 2 tool calls · read 1, write 1"),
        "{frame}"
    );
    assert_eq!(app.next_item, 0);
    assert!(app.publication.is_none());

    app.notice(Notice::Committed(Record {
        seq: Seq(3),
        entry: Entry::TurnEnded {
            turn: TurnId(1),
            outcome: TurnOutcome::Completed,
            wall_ms: WallMs(1),
        },
    }))
    .unwrap();
    app.notice(Notice::TurnSettled {
        turn: TurnId(1),
        outcome: TurnOutcome::Completed,
    })
    .unwrap();
    for _ in 0..2 {
        app.render(now, &mut out).unwrap();
    }
    assert_eq!(app.next_item, 2);
    assert!(app.open_group_rows().is_empty());

    burst(&mut app, b"/tools compact\r");
    assert_eq!(app.tool_display, ToolDisplay::Compact);
    tool(&mut app, 2, 4, "read");
    tool(&mut app, 2, 5, "write");
    for _ in 0..2 {
        app.render(now, &mut out).unwrap();
    }
    assert_eq!(app.active, Some(TurnId(2)));
    assert_eq!(app.next_item, 4);
    let ansi = String::from_utf8(out.into_inner()).unwrap();
    let published: Vec<_> = ansi
        .split("\x1b[?25l\x1b[?7l\x1b[0m")
        .skip(1)
        .map(|s| s.split_once("\x1b[?7h").unwrap().0)
        .collect();
    assert_eq!(published.len(), 7, "{published:?}");
    assert!(published[0].contains("ion"));
    assert!(published[1].is_ascii());
    assert_eq!(published[2].matches("2 tool calls").count(), 1);
    for (row, text) in published[3..].iter().zip(["├", "└", "•", "•"]) {
        assert!(row.contains(text), "{row:?}");
    }
}
