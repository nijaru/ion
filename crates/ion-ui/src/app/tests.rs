#![allow(clippy::unwrap_used)]

mod frames;

use ion_session::{LiveTail, Seq, TurnId};

use super::TuiApp;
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
fn review_uses_the_successful_occurrence_and_full_path_not_the_display_target() {
    use ion_ai::{ContentPart, Message, Role, StopReason};
    use ion_session::{AttemptId, Entry, OccurrenceId, Record, ToolStatus};
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    let path = format!(
        "dir/{}-hidden-middle-{}.rs",
        "a".repeat(105),
        "z".repeat(70)
    );
    let calls = [
        ("edit", "failed.rs", ToolStatus::Error),
        ("write", "unknown.rs", ToolStatus::Unknown),
        ("edit", "skipped.rs", ToolStatus::Skipped),
        ("read", "unrelated.rs", ToolStatus::Ok),
        ("write", path.as_str(), ToolStatus::Ok),
    ];
    let parts = calls
        .iter()
        .enumerate()
        .map(|(i, (name, path, _))| ContentPart::ToolCall {
            id: i.to_string(),
            name: (*name).into(),
            args: serde_json::json!({"path":path,"content":"example"}),
            replay: None,
        })
        .collect();
    app.session.transcript.apply(&Record {
        seq: Seq(1),
        entry: Entry::AssistantCommitted {
            facts: vec![],
            turn,
            attempt: AttemptId(1),
            input_rev: Seq(0),
            msg: Message {
                role: Role::Assistant,
                parts,
            },
            stop: StopReason::ToolUse,
            usage: None,
            response_id: None,
        },
    });
    for (i, (tool, _, status)) in calls.into_iter().enumerate() {
        app.session.transcript.apply(&Record {
            seq: Seq(i as u64 + 2),
            entry: Entry::ToolResult {
                evidence: if tool == "write" && status == ToolStatus::Ok {
                    ion_session::ToolEvidence::publication(vec![path.clone()])
                } else {
                    Default::default()
                },
                turn,
                occ: OccurrenceId {
                    seq: Seq(1),
                    idx: i as u16,
                },
                call_id: i.to_string(),
                tool: tool.into(),
                status,
                model_view: "result".into(),
                artifact: None,
                compact: None,
                scratch: None,
                images: vec![],
            },
        });
    }
    app.ui.composer.insert("my draft");
    key(&mut app, Key::AltChar('c'));
    let rows = &app.session.menu.as_ref().unwrap().all_rows;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].label.contains("hidden-middle"));
    key(&mut app, Key::Ctrl('r'));
    assert_eq!(app.ui.composer.text(), "my draft", "unpainted choice");
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    key(&mut app, Key::Ctrl('r'));
    assert!(app.ui.composer.text().contains(&path));
    assert_eq!(app.next_action(), None);
    key(&mut app, Key::Escape);
    assert_eq!(app.ui.composer.text(), "my draft");
}

#[test]
fn interrupted_agent_transfers_live_rows_before_the_turn_ends() {
    use crate::{Anchor, Mode, Paint, ShadowDiff};
    use ion_agent::Notice;
    use ion_session::{AgentUpdate, AttemptId, Entry, Record};

    let mut app = TuiApp::new(40, 12);
    app.set_mode(Mode::Fullscreen);
    let turn = TurnId(1);
    let attempt = AttemptId(1);
    app.notice(Notice::Committed(Record {
        seq: Seq(1),
        entry: Entry::AgentProgress {
            turn,
            attempt,
            update: AgentUpdate::Text("partial reply  \n".repeat(30)),
        },
    }))
    .unwrap();
    app.update_live(Paint::Stream);
    app.scroll(-10);
    assert!(matches!(
        app.viewport().anchor(),
        Some(Anchor::LiveTail { .. })
    ));

    app.notice(Notice::Committed(Record {
        seq: Seq(2),
        entry: Entry::AgentInterrupted { turn, attempt },
    }))
    .unwrap();
    key(&mut app, Key::Ctrl('o'));
    app.render(std::time::Instant::now(), &mut ShadowDiff::new(Vec::new()))
        .unwrap();
    assert_eq!(app.session.live_rows.len(), 0);
    assert!(matches!(app.viewport().anchor(), Some(Anchor::Item { id, .. }) if id.seq == Seq(2)));
}

#[test]
fn live_anchor_tracks_source_through_repeated_resize_and_stream_growth() {
    use crate::{Mode, Paint};
    for mode in [Mode::Viewer, Mode::Fullscreen] {
        let mut app = TuiApp::new(32, 10);
        app.set_mode(mode);
        app.activate(TurnId(1));
        let mut text = (0..180).map(|i| format!("word{i:03} ")).collect::<String>();
        app.live(TurnId(1), Seq(0), tail(&text));
        app.update_live(Paint::Stream);
        app.scroll(-15);
        let first = |app: &mut TuiApp| {
            app.session
                .viewport
                .snapshot(&[], app.session.live_rows.slices(), 1)[0]
                .text()
        };
        let original = first(&mut app);
        let word = original.split_whitespace().next().unwrap();
        for width in [77, 21, 53, 32] {
            app.resize(width, 10);
            text.push_str("more output ");
            app.live(TurnId(1), Seq(0), tail(&text));
            app.update_live(Paint::Stream);
            let line = first(&mut app);
            assert!(line.contains(word), "{width}: {original:?} -> {line:?}");
        }
        assert_eq!(first(&mut app), original);
        key(&mut app, Key::CtrlEnd);
        assert!(app.session.viewport.follow_tail());
    }
}

#[test]
fn live_scroll_anchor_survives_commit_and_ctrl_end_resumes_following() {
    use ion_agent::Notice;
    use ion_ai::{ContentPart, Message, Role, StopReason};
    use ion_session::{AttemptId, Entry, Record, WallMs};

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
            .join("  \n");
        app.notice(Notice::Live {
            rev: Seq(1),
            turn: Some(turn),
            tail: LiveTail {
                reasoning: reasoning.into(),
                ..tail(&text)
            }
            .into(),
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
                    matches!(app.session.viewport.anchor(), Some(Anchor::Item { id, .. }) if id.seq == Seq(1))
                );
            } else {
                assert_eq!(
                    app.session.viewport.anchor(),
                    Some(Anchor::LiveTail { row: 0 })
                );
            }
        }
        key(&mut app, Key::CtrlEnd);
        key(&mut app, Key::PageUp);
        assert!(matches!(
            app.session.viewport.anchor(),
            Some(Anchor::LiveTail { .. })
        ));
        let first = |app: &mut TuiApp| {
            app.session
                .viewport
                .set_geometry(24, true, app.ui.thinking, ToolDisplay::default());
            app.session.viewport.snapshot(
                app.session.transcript.items(),
                app.session.live_rows.slices(),
                1,
            )
        };
        let at = first(&mut app);
        if mode == Mode::Fullscreen {
            app.set_mode(Mode::Viewer);
            key(&mut app, Key::CtrlEnd);
            app.resize(18, 9);
            app.update_live(Paint::Stream);
        }
        app.notice(Notice::Committed(Record {
            seq: Seq(2),
            entry: Entry::AssistantCommitted {
                facts: vec![],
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
        if mode == Mode::Fullscreen {
            key(&mut app, Key::Escape);
        }
        assert!(
            matches!(app.session.viewport.anchor(), Some(Anchor::Item { id, .. }) if id.seq == Seq(2))
        );
        assert_eq!(first(&mut app), at);
        if mode == Mode::Fullscreen {
            app.ui.composer.insert("draft");
            key(&mut app, Key::Home);
            key(&mut app, Key::End);
            key(&mut app, Key::Char('!'));
            assert_eq!(app.ui.composer.text(), "draft!");
            assert!(!app.session.viewport.follow_tail());
        }
        for event in Decoder::default().feed(end) {
            app.step(event, None).unwrap();
        }
        assert!(app.session.viewport.follow_tail());
    }
}

#[test]
fn an_aborted_stream_keeps_a_committed_anchor() {
    use ion_agent::Notice;
    use ion_ai::{ContentPart, Message, Role};
    use ion_session::{AttemptId, Entry, Record, WallMs};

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
        tail: tail(&"row  \n".repeat(20)).into(),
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
            outcome: ion_session::TurnOutcome::Stopped,
            wall_ms: WallMs(1),
        },
    }))
    .unwrap();
    assert!(
        matches!(app.session.viewport.anchor(), Some(crate::view::Anchor::Item { id, .. }) if id.seq == Seq(3))
    );
    assert!(app.session.transcript.live().text.is_empty());
}

#[test]
fn reentering_history_disarms_exit_and_removes_the_clear_notice() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("previous".into()).unwrap();
    for _ in 0..2 {
        key(&mut app, Key::Ctrl('c'));
        key(&mut app, Key::Up);
        assert_eq!(app.ui.composer.text(), "previous");
        assert_eq!(app.ui.status, None);
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn clearing_an_oversized_draft_does_not_offer_undo() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("prefix");
    app.ui.composer.insert(&"x".repeat(2 * 1024 * 1024));
    key(&mut app, Key::Ctrl('c'));
    assert_eq!(
        app.ui.status.as_deref(),
        Some("Draft cleared · too large to undo")
    );
    key(&mut app, Key::Ctrl('-'));
    assert!(app.ui.composer.text().is_empty());
}

#[test]
fn idle_ctrl_c_clears_draft_before_exit() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("draft");
    burst(&mut app, b"\x1b[99;5:1u\x1b[99;5:2u\x1b[99;5:2u");
    assert!(app.ui.composer.text().is_empty());
    assert_eq!(
        app.ui.status.as_deref(),
        Some("Draft cleared · Ctrl+- to undo")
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
    assert!(app.session.pending.starting() && !app.session.pending.in_flight());
    assert_eq!(app.next_action(), Some(submit(Intent::Start, "first")));
    assert_eq!(app.next_action(), None);
    let turn = TurnId(3);
    app.admitted(turn);
    assert!(!app.session.pending.starting());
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
    assert_eq!(app.next_action(), None);
    assert_eq!(app.queued(), 2);
    app.settle(turn);
    assert_eq!(app.next_action(), Some(submit(Intent::FollowUp, "second")));
    app.admitted(TurnId(8));
    app.settle(TurnId(8));
    assert_eq!(app.next_action(), Some(submit(Intent::FollowUp, "third")));
}

#[test]
fn mixed_input_is_dispatched_or_recalled_once_across_turn_boundaries() {
    // Vary the order of Enter and Alt+Enter, when admission completes, and
    // whether recall wins before or after an unclaimed turn settles.
    let inputs = ["one", "two", "three", "four"];
    let turn = TurnId(3);
    for mask in 0..1 << inputs.len() {
        let (steers, later): (Vec<_>, Vec<_>) =
            (0..inputs.len()).partition(|i| mask & (1 << i) == 0);
        for admitted_at in 0..=inputs.len() {
            for settled in [true, false] {
                let mut app = TuiApp::new(80, 24);
                app.queue_prompt("start".into(), false);
                app.session.task_pending = true;
                assert_eq!(app.next_action(), None);
                app.session.task_pending = false;
                assert_eq!(app.next_action(), Some(submit(Intent::Start, "start")));
                for (i, text) in inputs.iter().enumerate() {
                    if i == admitted_at {
                        app.admitted(turn);
                    }
                    app.queue_prompt(text.to_string(), later.contains(&i));
                }
                if admitted_at == inputs.len() {
                    app.admitted(turn);
                }
                app.session.task_pending = true;
                assert_eq!(app.next_action(), None);
                if settled {
                    app.settle(turn);
                }
                let remaining: Vec<_> = steers.iter().chain(&later).map(|&i| inputs[i]).collect();
                assert_eq!(
                    app.queue()
                        .map(|entry| entry.preview(80).1)
                        .collect::<Vec<_>>(),
                    remaining
                );
                assert_eq!(app.next_action(), None, "task has not joined");
                app.session.task_pending = false;
                app.dequeue();
                app.settle(turn);
                assert_eq!(app.ui.composer.text(), remaining.join("\n\n"));
                assert_eq!(app.next_action(), None);
            }
        }
    }
}

#[test]
fn polling_actions_cannot_claim_steering() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(7);
    app.activate(turn);
    burst(&mut app, b"first\rsecond\rthird\r");
    assert_eq!(app.queued(), 3);
    assert!(app.session.transcript.items().is_empty());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.queued(), 3);
    key(&mut app, Key::AltUp);
    assert_eq!(app.ui.composer.text(), "first\n\nsecond\n\nthird");
    assert_eq!(app.queued(), 0);
    assert_eq!(app.next_action(), None);
}

#[test]
fn restoring_a_queued_skill_keeps_the_invocation_only_when_it_stands_alone() {
    let invocation = "/skill:report task";
    type Restore = fn(&mut TuiApp);
    let paths: [(&str, Restore); 3] = [
        ("dequeue", |app| key(app, Key::AltUp)),
        ("stop", TuiApp::restore_on_stop),
        ("switch", TuiApp::save_switch_draft),
    ];
    for (path, restore) in paths {
        for (draft, extra, expected) in [
            ("", false, invocation),
            ("draft", false, "expanded\n\ndraft"),
            ("", true, "expanded\n\nother"),
            ("draft", true, "expanded\n\nother\n\ndraft"),
        ] {
            for preview in [false, true] {
                let mut app = TuiApp::new(80, 24);
                app.activate(TurnId(7));
                app.queue_input(
                    "expanded".into(),
                    app.delivery(true),
                    Some(invocation.into()),
                );
                if extra {
                    app.queue_prompt("other".into(), true);
                }
                app.ui.composer.insert(draft);
                if preview {
                    app.ui.composer.remember("older".into()).unwrap();
                    key(&mut app, Key::Home);
                    key(&mut app, Key::Up);
                    assert_eq!(app.ui.composer.text(), "older");
                }
                restore(&mut app);
                assert_eq!(
                    app.ui.composer.text(),
                    expected,
                    "{path} draft={draft:?} extra={extra} preview={preview}"
                );
                assert!(!app.ui.composer.literal());
                assert_eq!(app.queued(), 0);
            }
        }
    }
}

#[test]
fn queue_recall_does_not_duplicate_a_history_preview_or_lose_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(7));
    app.ui.composer.remember("older prompt".into()).unwrap();
    burst(&mut app, b"queued\rdraft");
    key(&mut app, Key::Left);
    key(&mut app, Key::Up);
    key(&mut app, Key::Up);
    assert_eq!(app.ui.composer.text(), "older prompt");
    key(&mut app, Key::AltUp);
    assert_eq!(app.ui.composer.text(), "queued\n\ndraft");
    assert_eq!(app.ui.composer.caret(), "queued\n\ndraf".len());
    assert_eq!(app.queued(), 0);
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
        assert!(!app.session.pending.starting());
        assert!(!app.stopping());
        assert_eq!(app.ui.composer.text(), draft);
    }
}

#[test]
fn in_flight_start_can_be_interrupted_before_its_receipt() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"first\rsecond\r");
    assert_eq!(app.next_action(), Some(submit(Intent::Start, "first")));
    assert!(app.session.active.is_none());
    key(&mut app, Key::Escape);
    assert!(app.stopping());
    let turn = TurnId(11);
    app.admitted(turn);
    assert_eq!(app.next_action(), Some(Action::Interrupt));
    app.settle(turn);
    assert!(app.stopping());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.queued(), 0);
    assert_eq!(app.ui.composer.text(), "second");
}

#[test]
fn withdrawing_prompts_never_turns_a_command_draft_into_model_input() {
    for command in ["!!printf LOCAL_ONLY", " !echo local", "/settings"] {
        for restore in [
            TuiApp::dequeue,
            TuiApp::restore_on_stop,
            TuiApp::save_switch_draft,
        ] {
            let mut app = TuiApp::new(80, 24);
            app.activate(TurnId(1));
            app.queue_prompt("!literal".into(), false);
            app.queue_prompt("next".into(), true);
            app.ui.composer.insert(command);
            app.ui.composer.key(Key::Home);
            assert!(app.ui.composer.suggest_prompt("older".into()));
            restore(&mut app);
            assert_eq!(app.queued(), 0);
            assert_eq!(app.ui.composer.text(), command);
            assert!(app.ui.status.as_deref().unwrap().contains("history"));
            app.ui.composer.key(Key::Up);
            assert_eq!(app.ui.composer.text(), "!literal\n\nnext");
            assert!(app.ui.composer.literal());
            key(&mut app, Key::Enter);
            assert_eq!(app.ui.composer.text(), command);
            assert_eq!(app.queued(), 1);
        }
    }
}

#[test]
fn queue_restoration_preserves_an_edited_command_recall_and_its_parked_draft() {
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    app.queue_prompt("review".into(), true);
    let c = &mut app.ui.composer;
    c.insert("parked");
    assert!(c.suggest_command("!!printf ".into()));
    c.insert("LOCAL_ONLY");
    app.restore_on_stop();
    let c = &mut app.ui.composer;
    assert_eq!(c.text(), "!!printf LOCAL_ONLY");
    assert_eq!(c.history().next().unwrap().text(), "review");
    assert_eq!(c.take(), "!!printf LOCAL_ONLY");
    assert_eq!(c.text(), "parked");
}

#[test]
fn restored_queue_keeps_command_like_prompts_literal_above_a_draft() {
    for text in ["!literal", "/quit"] {
        let mut app = TuiApp::new(80, 24);
        app.queue_prompt(text.into(), false);
        app.ui.composer.insert("draft");
        key(&mut app, Key::Escape);
        key(&mut app, Key::Enter);
        assert_eq!(
            app.next_action(),
            Some(submit(Intent::Start, &format!("{text}\n\ndraft")))
        );
    }
}

#[test]
fn cancelling_operator_recovery_keeps_the_paused_command() {
    for in_flight in [false, true] {
        let mut app = TuiApp::new(80, 24);
        let turn = TurnId(1);
        app.activate(turn);
        app.session.passive = true;
        app.session.operator = true;
        burst(&mut app, b"/recover\rhold this\r");
        if in_flight {
            assert_eq!(app.next_action(), Some(Action::Resume));
            app.admission_failed();
        } else {
            key(&mut app, Key::Escape);
            assert_eq!(app.next_action(), None);
            assert_eq!(
                app.ui.status.as_deref(),
                Some("Recovery cancelled; turn remains paused")
            );
        }
        assert!(app.session.passive && app.session.operator);
        assert_eq!(app.ui.composer.take(), "hold this");
        assert_eq!(app.queued(), 0);
        // A prompt entered during the next recovery must wait for settlement,
        // not steer a shell command that cannot accept model input.
        burst(&mut app, b"/recover\rnext\r");
        assert_eq!(app.next_action(), Some(Action::Resume));
        app.admitted(turn);
        assert_eq!(app.next_action(), None);
        app.settle(turn);
        assert_eq!(app.next_action(), Some(submit(Intent::FollowUp, "next")));
    }
}

#[test]
fn failed_resume_restores_steers_without_guessing_a_turn() {
    let mut app = TuiApp::new(80, 24);
    app.session.passive = true;
    burst(&mut app, b"/recover\rqueued\rdraft");
    assert_eq!(app.next_action(), Some(Action::Resume));
    assert_eq!(app.next_action(), None);
    app.admission_failed();
    assert!(!app.session.pending.starting());
    assert_eq!(app.ui.composer.text(), "queued\n\ndraft");
    assert_eq!(app.next_action(), None);
}

#[path = "tests/sessions.rs"]
mod sessions;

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
    app.ui.status = Some("previous".into());
    app.ui.composer.insert("/new");
    key(&mut app, Key::Enter);
    assert_eq!(app.ui.composer.text(), "");
    assert_eq!(app.ui.status, None);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::Navigate(crate::Navigation::Open(None)))
    );
}

#[test]
fn escape_in_history_restores_the_previous_mode_without_interrupting() {
    for mode in [crate::Mode::Inline, crate::Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        app.activate(TurnId(1));
        app.set_mode(crate::Mode::Viewer);
        assert_eq!(app.mode(), crate::Mode::Viewer);
        key(&mut app, Key::Escape);
        assert_eq!(app.mode(), mode);
        assert_eq!(app.next_action(), None);
        assert_eq!(app.session.active, Some(TurnId(1)));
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
        app.ui.composer.insert("unsent draft");
        key(&mut app, Key::Left);
        let caret = app.ui.composer.caret();
        app.set_mode(crate::Mode::Viewer);
        key(&mut app, Key::Ctrl('c'));
        assert_eq!(app.mode(), crate::Mode::Inline);
        assert_eq!(app.ui.composer.text(), "unsent draft");
        assert_eq!(app.ui.composer.caret(), caret);
        assert_eq!(app.session.active, active);
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn sgr_mouse_wheel_scrolls_viewer() {
    use crate::{Decoder, Mode};
    use ion_ai::{ContentPart, Message, Role};
    use ion_session::{Entry, Record, WallMs};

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
        assert!(app.session.viewport.anchor().is_some());
        for event in dec.feed(b"\x1b[<65;5;5M") {
            app.step(event, None).unwrap();
        }
        assert!(app.session.viewport.anchor().is_none());
        assert!(app.ui.composer.text().is_empty());
    }
}

#[tokio::test]
async fn startup_identity_is_published_once_and_footer_shows_model_and_workspace() {
    use ion_agent::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_ai::Effort;

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("ion-tui");
    std::fs::create_dir(&cwd).unwrap();
    let session = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("desktop".into()),
            model: ModelId("qwen4-35b-a3b".into()),
        },
    )
    .effort(Effort::High)
    .cwd(&cwd)
    .context_window(262_000)
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let mut app = TuiApp::new(80, 24);
    app.session.snapshot = super::session::Snapshot::read(&session, &()).await.unwrap();
    let now = std::time::Instant::now();
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(now, &mut out).unwrap();
    assert_eq!(24 - app.dock_layout().live.start, 5);
    let frame = out.shadow().unwrap();
    assert_eq!(frame.cursor(), Some((1, 21)));
    let row: String = frame.cells().iter().skip(23 * 80).map(|c| c.ch).collect();
    let (workspace, _) = row.split_once(" · ").expect("workspace separator");
    assert!(
        std::path::Path::new(workspace.trim()).ends_with("ion-tui"),
        "{row}"
    );
    assert!(row.ends_with("qwen4-35b-a3b · high "), "{row}");
    assert!(row.contains(" · ephemeral"));
    assert!(row.contains("0.0%/262k · desktop/"));
    assert!(!row.contains("/help") && row.contains("desktop/"));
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
    assert!(!rows[0].contains("commands"));

    let rule = |app: &mut TuiApp, w| {
        app.step(crate::TermEvent::Resize(w, 18), None).unwrap();
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        frame
            .cells()
            .chunks(usize::from(w))
            .map(|line| line.iter().map(|c| c.ch).collect::<String>())
            .find(|line| line.contains("commands") || line.contains("/providers"))
    };
    for mode in [crate::Mode::Inline, crate::Mode::Fullscreen] {
        app.set_mode(mode);
        assert!(
            rule(&mut app, 80)
                .unwrap()
                .contains("Enter send · / commands · Ctrl+L model")
        );
        assert!(
            rule(&mut app, 42)
                .unwrap()
                .contains("/ commands · Ctrl+L model")
        );
        assert_eq!(
            rule(&mut app, 22).unwrap().trim_matches(['─', ' ']),
            "/ commands"
        );
        app.ui.composer.insert("draft");
        assert!(rule(&mut app, 80).is_none());
        app.ui.composer.take();
    }
    app.session
        .snapshot
        .settings
        .as_mut()
        .unwrap()
        .model_available = false;
    assert!(rule(&mut app, 22).unwrap().contains("/providers"));
    app.activate(TurnId(1));
    assert!(rule(&mut app, 80).is_none());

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
        app.ui.composer.insert("/foo stuff");
        key(&mut app, Key::AltEnter);
        assert_eq!(
            app.ui.status.as_deref(),
            Some("Unknown command \"/foo\". Type /help for commands.")
        );
        assert!(app.next_action().is_none());
        assert_eq!(app.ui.composer.take(), "/foo stuff");
        app.ui.composer.insert("/help");
        key(&mut app, Key::Enter);
        assert!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .title()
                .starts_with("Shortcuts and commands")
        );
        assert!(app.next_action().is_none());
        key(&mut app, Key::Escape);
        assert_eq!(app.session.active.is_some(), active);
        app.ui.composer.insert("//literal");
        key(&mut app, Key::Enter);
        if active {
            assert_eq!(app.next_action(), None);
            assert_eq!(app.queue().next().unwrap().preview(80).1, "/literal");
        } else {
            assert!(
                matches!(app.next_action(), Some(Action::Submit { text, .. }) if text == "/literal")
            );
        }
        app.ui.composer.insert("/quit");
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
            active_tools: vec![ion_session::ActiveTool::new("bash: python3 hello.py")],
            ..LiveTail::default()
        },
    );
    app.render(std::time::Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(all.contains("Working ─"));
    assert_eq!(all.matches("python3 hello.py").count(), 1);
    assert!(all.contains("• Bash python3 hello.py"));
    app.set_mode(crate::Mode::Viewer);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(all.contains("• Bash python3 hello.py"));
    assert!(!all.contains("Working"));
    app.live(TurnId(1), Seq(0), LiveTail::default());
    app.update_live(crate::Paint::Stream);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert!(!all.contains("python3 hello.py"));
}

#[test]
fn scrolled_output_tracks_its_occurrence_across_siblings_disclosure_and_commit() {
    use crate::{Anchor, Mode, Paint};
    use ion_session::{ActiveTool, Entry, OccurrenceId, Record, ToolStatus};
    let mut app = TuiApp::new(40, 12);
    let turn = TurnId(1);
    app.activate(turn);
    app.set_mode(Mode::Fullscreen);
    let output = "first\nsecond\nthird\nlast";
    let tool = |idx| ActiveTool {
        occ: Some(OccurrenceId { seq: Seq(1), idx }),
        label: "bash: same".into(),
        output: output.into(),
    };
    let live = |app: &mut TuiApp, active_tools| {
        app.live(
            turn,
            Seq(0),
            LiveTail {
                active_tools,
                ..Default::default()
            },
        );
        app.update_live(Paint::Immediate);
    };
    live(&mut app, vec![tool(1)]);
    // Scroll from the last line to 'third', not to the clipped tail's start.
    app.session
        .viewport
        .scroll_items(&[], app.session.live_rows.len(), 1, -1);
    let anchored_row = |app: &TuiApp| match app.session.viewport.anchor() {
        Some(Anchor::LiveTail { row }) => row,
        other => panic!("expected live anchor, got {other:?}"),
    };
    assert_eq!(anchored_row(&app), 2);
    live(&mut app, vec![tool(0), tool(1), tool(2)]);
    assert_eq!(anchored_row(&app), 1);
    key(&mut app, Key::Ctrl('o'));
    app.update_live(Paint::Immediate);
    // Disclosure restores 'third' under the second title, then the first.
    assert_eq!(anchored_row(&app), 6);
    live(&mut app, vec![tool(1), tool(2)]);
    assert_eq!(anchored_row(&app), 2);
    live(&mut app, vec![tool(1)]);
    assert_eq!(anchored_row(&app), 2);
    app.set_mode(Mode::Viewer);
    // A late result must transfer the parked position too, even if the
    // occurrence has already left the live snapshot.
    live(&mut app, vec![tool(2)]);
    app.committed(
        &Record {
            seq: Seq(1),
            entry: Entry::ToolResult {
                turn,
                occ: tool(1).occ.unwrap(),
                call_id: "target".into(),
                tool: "bash".into(),
                status: ToolStatus::Ok,
                model_view: output.into(),
                evidence: Default::default(),
                artifact: None,
                compact: None,
                scratch: None,
                images: vec![],
            },
        },
        false,
        &(),
    );
    app.update_live(Paint::Immediate);
    app.set_mode(Mode::Fullscreen);
    assert!(
        matches!(app.session.viewport.anchor(), Some(Anchor::Item { id, source, .. })
        if id.seq == Seq(1) && source == 1 + "first\nsecond\n".len())
    );
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let top: String = frame.cells()[..40].iter().map(|c| c.ch).collect();
    assert!(top.contains("third"), "{top}");
}

#[test]
fn history_finds_a_clipped_running_tool_and_follows_when_it_finishes() {
    use crate::{Mode, Paint, view::Anchor};

    let mut app = TuiApp::new(24, 12);
    let turn = TurnId(1);
    app.activate(turn);
    app.set_mode(Mode::Viewer);
    app.live(
        turn,
        Seq(0),
        LiveTail {
            active_tools: vec![ion_session::ActiveTool::new("bash: echo 123456789")],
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
        app.session.viewport.anchor(),
        Some(Anchor::LiveTail { .. })
    ));
    app.live(turn, Seq(0), LiveTail::default());
    app.update_live(Paint::Stream);
    app.update_search();
    assert!(app.session.search.as_ref().unwrap().hit().is_none());
    assert!(app.session.viewport.follow_tail());
    app.live(turn, Seq(0), tail("streaming reply"));
    app.update_live(Paint::Stream);
    assert!(app.session.viewport.follow_tail());
}

#[test]
fn composer_rules_and_activity_only_animate_during_work() {
    use std::time::{Duration, Instant};

    use crate::{Mode, ShadowDiff, view::style::ACCENT};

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
                    .all(|c| c.ch == '─' && c.style == ACCENT)
            );
        }
        assert_eq!(frame.cells()[9 * 72 + 1].ch, ' ');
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
        assert!(text.starts_with("─── ⠼ Working ─"));
        assert_eq!(rule[4].style, ACCENT);
        assert!(
            app.render(now + Duration::from_millis(2450), &mut out)
                .unwrap()
                .is_none()
        );
        app.set_compacting(true);
        app.queue_prompt("next".into(), true);
        app.render(now + Duration::from_secs(3), &mut out).unwrap();
        app.render(now + Duration::from_millis(4200), &mut out)
            .unwrap();
        let text: String = out.shadow().unwrap().cells()[8 * 72..9 * 72]
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(text.contains("⠹ Compacting context · Esc stops turn"));
        app.render(now + Duration::from_secs(8), &mut out).unwrap();
        assert!(
            app.activity_row(72)
                .unwrap()
                .text()
                .contains("Compacting context · 5s")
        );
        assert!(!app.activity_row(20).unwrap().text().contains("5s"));
        app.set_compacting(false);
        app.settle(TurnId(1));
        app.dequeue();
        app.render(now + Duration::from_secs(9), &mut out).unwrap();
        assert!(
            app.render(now + Duration::from_secs(10), &mut out)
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
            reasoning: format!("**thought**{}", "\nmore".repeat(12)),
            ..LiveTail::default()
        },
    );
    app.update_live(Paint::Stream);
    assert_eq!(app.session.live_rows.slices()[1][0].text(), "Thinking…");
    assert!(app.activity_row(80).unwrap().text().contains("Working"));
    let mut decoder = Decoder::default();
    for _ in 0..2 {
        for event in decoder.feed(b"\x14") {
            app.step(event, None).unwrap();
        }
        app.update_live(Paint::Immediate);
        if app.ui.thinking {
            let row = &app.session.live_rows.slices()[1][0];
            assert_eq!(row.text(), "**thought**");
            assert_eq!(row.spans[0].style, THINK);
            assert!(app.dock_layout().live.len() >= 13);
            assert_eq!(
                app.session
                    .snapshot
                    .lines(80, 24, &app.session.usage, app.ui.status_options, 0)[0]
                    .text(),
                ""
            );
        } else {
            assert_eq!(app.session.live_rows.slices()[1][0].text(), "Thinking…");
        }
    }
    assert!(!app.ui.thinking);
}
