use super::*;

#[test]
fn cycling_cut_prompts_preserves_literal_submission() {
    let mut app = TuiApp::new(80, 24);
    app.restore_prompt("!not a shell command");
    burst(&mut app, b"\x15second\x15\x19\x1by\r");
    assert_eq!(
        app.next_action(),
        Some(submit(Intent::Start, "!not a shell command"))
    );
}

#[test]
fn a_recalled_literal_argument_does_not_redirect_a_shell_command_to_the_model() {
    let mut app = TuiApp::new(80, 24);
    app.ui
        .composer
        .remember_prompt("/skill:report weekly".into())
        .unwrap();
    burst(&mut app, b"\x1b[A\x05\x17\x03");
    assert!(app.ui.composer.text().is_empty());
    burst(&mut app, b"!echo \x19\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Shell("!echo weekly".into()))
    );
}

#[test]
fn copy_uses_committed_reply_boundaries_not_live_or_tool_only_output() {
    use ion_ai::{ContentPart, Message, Role, StopReason};
    use ion_session::{AttemptId, Entry, Record};

    let mut app = TuiApp::new(80, 24);
    let copy = |app: &mut TuiApp, parts, stop| {
        let rev = app.session.transcript.rev();
        assert!(app.session.transcript.apply(&Record {
            seq: Seq(rev.0 + 1),
            entry: Entry::AssistantCommitted {
                facts: vec![],
                turn: TurnId(1),
                attempt: AttemptId(rev.0 + 1),
                input_rev: rev,
                msg: Message {
                    role: Role::Assistant,
                    parts
                },
                stop,
                usage: None,
                response_id: None,
            },
        }));
        app.session.transcript.set_live(tail("provisional"));
        app.copy_answer();
        app.session.copy.take()
    };
    let parts = vec![
        ContentPart::Text("  hel".into()),
        ContentPart::Reasoning {
            text: "private".into(),
            sig: None,
            source: None,
        },
        ContentPart::ResponsesText {
            text: "lo\n".into(),
            refusal: false,
            replay: None,
        },
    ];
    assert_eq!(
        copy(&mut app, parts, StopReason::EndTurn).as_deref(),
        Some("  hello\n")
    );
    let tool = vec![
        ContentPart::Text(" ".into()),
        ContentPart::ToolCall {
            id: "1".into(),
            name: "read".into(),
            args: Default::default(),
            replay: None,
        },
    ];
    for stop in [StopReason::ToolUse, StopReason::EndTurn] {
        assert_eq!(
            copy(&mut app, tool.clone(), stop).as_deref(),
            Some("  hello\n")
        );
    }
    assert_eq!(copy(&mut app, vec![], StopReason::EndTurn), None);
    assert_eq!(
        app.ui.status.as_deref(),
        Some("No committed assistant text to copy")
    );
    let long = ContentPart::Text("x".repeat(65537));
    assert_eq!(copy(&mut app, vec![long], StopReason::EndTurn), None);
    assert!(app.ui.status.as_deref().unwrap().contains("64 KiB"));
}

fn row(i: usize, label: String) -> crate::PickerRow<crate::SessionTarget> {
    crate::PickerRow {
        id: crate::SessionTarget {
            path: format!("/logs/{i}.db").into(),
            named: false,
            id: ion_session::SessionId(format!("id-{i}")),
            rev: ion_session::Seq(4),
            digest: [0; 32],
            workspace: Some("/work".into()),
        },
        label,
        available: true,
    }
}

#[test]
fn resume_picks_sessions_even_if_recovery_is_available() {
    let mut app = TuiApp::new(80, 24);
    burst(&mut app, b"/recover\r");
    assert_eq!(app.ui.status.as_deref(), Some("No paused turn to recover"));
    assert_eq!(app.next_action(), None);
    app.session.passive = true;
    burst(&mut app, b"/resume\r");
    let (folder, all) = app.sessions_request().unwrap();
    assert!(!all);
    key(&mut app, Key::Tab);
    let (all_folders, all) = app.sessions_request().unwrap();
    assert!(all && folder != all_folders);
    app.sessions_loaded(folder, Err("stale".into()), false);
    assert_eq!(app.sessions_request(), Some((all_folders, true)));
    app.sessions_loaded(
        all_folders,
        Ok(vec![crate::PickerRow {
            id: crate::SessionTarget {
                path: "/sessions/saved.db".into(),
                named: false,
                id: ion_session::SessionId("saved".into()),
                rev: ion_session::Seq(4),
                digest: [0; 32],
                workspace: None,
            },
            label: "Other folder".into(),
            available: true,
        }]),
        false,
    );
    assert_eq!(
        app.session.menu.as_ref().unwrap().title(),
        "Sessions · all (1/1) · Recent activity"
    );
    assert_eq!(app.next_action(), None);
    key(&mut app, Key::Escape);
    burst(&mut app, b"/recover\r");
    assert_eq!(app.next_action(), Some(Action::Resume));
}

#[test]
fn resume_sorts_across_pages_and_previews_the_highlighted_session() {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    let mut old = row(1, "active".into());
    old.id.id.0 = "01912345-0000-7000-8000-000000000000".into();
    let mut new = row(2, "new".into());
    new.id.id.0 = "fork-01912346-0000-7000-8000-000000000000".into();
    new.id.rev = ion_session::Seq(9);
    let mut first = vec![old];
    first.extend((3..52).map(|i| row(i, format!("untimed {i}"))));
    app.sessions_loaded(token, Ok(first), true);
    key(&mut app, Key::Ctrl('s'));
    assert_eq!(app.sessions_request(), Some((token, false)));
    app.sessions_loaded(token, Ok(vec![new]), false);
    let preview = |app: &mut TuiApp| {
        let layout = app.dock_layout();
        app.frame(&layout)
            .cells()
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
    };
    let text = preview(&mut app);
    assert!(
        text.contains("Newest created") && text.contains("Rev 9 · /work"),
        "{text}"
    );
    key(&mut app, Key::Down);
    assert!(preview(&mut app).contains("Rev 4 · /work"));
    key(&mut app, Key::Ctrl('p'));
    assert!(preview(&mut app).contains("/logs/1.db"));
    key(&mut app, Key::Ctrl('s'));
    assert!(preview(&mut app).contains("Recent activity"));
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label,
        "active"
    );
}

#[test]
fn failed_session_discovery_restores_the_queue_above_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    app.queue_prompt("later".into(), true);
    app.ui.composer.insert("draft");
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    app.sessions_loaded(token, Err("unavailable".into()), false);
    assert!(app.sessions_request().is_none());
    app.settle(TurnId(1));
    burst(&mut app, b"filter");
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "later\n\ndraft");
    assert_eq!(
        app.session.menu.as_ref().unwrap().warning.as_deref(),
        Some("Could not load sessions: unavailable — queued prompt restored")
    );
    key(&mut app, Key::Ctrl('c'));
    assert!(app.session.menu.is_none());
    assert_eq!(app.ui.composer.text(), "later\n\ndraft");
}

#[test]
fn resume_holds_followups_until_the_session_choice_is_resolved() {
    for switch in [false, true] {
        let mut app = TuiApp::new(80, 24);
        app.activate(TurnId(1));
        app.queue_prompt("later".into(), true);
        app.start_sessions();
        let (token, _) = app.sessions_request().unwrap();
        app.settle(TurnId(1));
        assert_eq!(app.next_action(), None);
        let target = row(1, "other".into());
        app.sessions_loaded(token, Ok(vec![target.clone()]), false);
        app.render(
            std::time::Instant::now(),
            &mut crate::ShadowDiff::new(Vec::new()),
        )
        .unwrap();
        assert_eq!(app.next_action(), None);
        if switch {
            key(&mut app, Key::Enter);
            assert_eq!(
                app.next_action(),
                Some(Action::Navigate(crate::Navigation::Open(Some(target.id))))
            );
            app.save_switch_draft();
            assert_eq!(app.ui.composer.text(), "later");
        } else {
            key(&mut app, Key::Escape);
            assert_eq!(app.next_action(), Some(submit(Intent::FollowUp, "later")));
        }
        assert_eq!(app.next_action(), None);
    }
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
                named: false,
                id: ion_session::SessionId(format!("shared-{name}")),
                rev: ion_session::Seq(4),
                digest: [0; 32],
                workspace: Some("/work".into()),
            },
            label: "Same title".into(),
            available: true,
        })
        .into();
    let expected = rows[0].id.clone();
    app.sessions_loaded(token, Ok(rows), false);
    key(&mut app, Key::Down);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    burst(&mut app, b"shared-");
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((1, 2))
    );
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Home);
    app.session.menu.as_mut().unwrap().paste("\x07");
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Open(Some(expected))))
    );
}

#[test]
fn resume_combines_fields_and_keeps_quoted_phrases_together() {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    let rows = vec![
        row(12, "Branch · fix   cache".into()),
        row(13, "Branch · fix the cache".into()),
        row(14, "Other · fix cache".into()),
    ];
    app.sessions_loaded(token, Ok(rows), false);
    for (query, count) in [
        ("CACHE branch fix", 2),
        ("branch \"fix cache\"", 1),
        ("id-13 /logs WORK branch", 1),
        ("fix missing", 0),
    ] {
        key(&mut app, Key::Ctrl('u'));
        burst(&mut app, query.as_bytes());
        let picker = &app.session.menu.as_ref().unwrap().picker;
        assert_eq!(picker.position().map_or(0, |(_, n)| n), count, "{query}");
    }
}

#[test]
fn conversation_search_is_lazy_and_retires_stale_rows_before_confirmation() {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    let first = row(1, "First".into());
    let second = row(2, "Second".into());
    app.sessions_loaded(token, Ok(vec![first.clone(), second.clone()]), false);
    assert!(app.session_search_key().is_none());
    burst(&mut app, b"  \"\"");
    assert!(app.session_search_key().is_none());
    key(&mut app, Key::Ctrl('u'));
    burst(&mut app, b"/logs"); // wholly satisfied by metadata
    assert!(app.session_search_key().is_none());
    burst(&mut app, b" needle");
    let old = app.session_search_key().unwrap();
    key(&mut app, Key::Ctrl('u'));
    assert!(app.session_search_key().is_none());
    burst(&mut app, b"second");
    let current = app.session_search_key().unwrap();
    app.searched_sessions(old, 2, vec![0, 1]);
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 1);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.searched_sessions(current, 1, vec![0]);
    let picker = &app.session.menu.as_ref().unwrap().picker;
    assert_eq!(picker.position(), Some((2, 2)));
    assert_eq!(picker.rows()[0].label, first.label);
    assert!(app.session_search_key().is_none());
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Open(Some(second.id))))
    );
}

fn full_page_with_one_pending_message() -> TuiApp {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    let mut rows = vec![row(0, "other".into())];
    rows.extend((1..50).map(|i| row(i, "needle".into())));
    app.sessions_loaded(token, Ok(rows), true);
    burst(&mut app, b"needle");
    app.sessions_loaded(token, Ok(vec![row(50, "needle".into())]), false);
    app
}

#[test]
fn late_conversation_hit_keeps_the_highlighted_session_across_the_page_edge() {
    let mut app = full_page_with_one_pending_message();
    let search = app.session_search_key().unwrap();
    let last = row(50, "needle".into());
    key(&mut app, Key::End);
    key(&mut app, Key::Up); // above Load more
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((50, 51))
    );
    app.searched_sessions(search, 1, vec![0]);
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Open(Some(last.id))))
    );
}

#[test]
fn exhausted_search_does_not_turn_load_more_into_resume() {
    use crate::app::commands::Choice;
    let mut app = full_page_with_one_pending_message();
    key(&mut app, Key::End);
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .id,
        Choice::MoreSessions
    );
    app.searched_sessions(app.session_search_key().unwrap(), 1, vec![]);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    key(&mut app, Key::Home);
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((1, 50))
    );
}

#[test]
fn sorting_sessions_keeps_pending_and_completed_conversation_matches() {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    app.sessions_loaded(
        token,
        Ok(vec![row(1, "one".into()), row(2, "two".into())]),
        false,
    );
    burst(&mut app, b"needle");
    let search = app.session_search_key().unwrap();
    app.searched_sessions(search, 1, vec![0]);
    key(&mut app, Key::Ctrl('s'));
    assert_eq!(app.session_search_key(), Some(search));
    app.searched_sessions(search, 1, vec![]);
    key(&mut app, Key::Ctrl('s'));
    assert_eq!(app.session_search_key(), None);
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label,
        "one"
    );
}

#[test]
fn named_filter_follows_the_query_across_pages_and_scopes() {
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    let unnamed = |i| row(i, "match · preview".into());
    app.sessions_loaded(token, Ok((0..50).map(unnamed).collect()), true);
    burst(&mut app, b"match\x0e");
    assert_eq!(app.sessions_request(), Some((token, false)));
    let mut named = unnamed(50);
    named.id.named = true;
    app.sessions_loaded(token, Ok(vec![named.clone()]), false);
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((1, 1))
    );
    key(&mut app, Key::Tab);
    let (token, all) = app.sessions_request().unwrap();
    assert!(all);
    named.label = "different".into();
    app.sessions_loaded(token, Ok(vec![named, unnamed(51)]), false);
    assert_eq!(app.session.menu.as_ref().unwrap().picker.position(), None);
    key(&mut app, Key::Ctrl('n'));
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((1, 1))
    );
    assert_eq!(app.sessions_request(), None);
}

#[test]
fn resume_pages_are_browsable_and_filter_edits_reuse_the_loaded_rows() {
    let row = |i| row(i, format!("title {i}"));
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    app.sessions_loaded(token, Ok((0..50).map(row).collect()), true);
    assert_eq!(app.sessions_request(), None);
    for _ in 0..50 {
        key(&mut app, Key::Down);
    }
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label,
        "Load more sessions…"
    );
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.sessions_request(), Some((token, false)));
    app.sessions_loaded(token, Ok((50..100).map(row).collect()), true);
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .id,
        crate::app::commands::Choice::Session(row(50).id)
    );
    assert_eq!(app.sessions_request(), None);
    burst(&mut app, b"ID-100");
    assert_eq!(app.sessions_request(), Some((token, false)));
    // The last page was requested for a different query; use the current text.
    key(&mut app, Key::Backspace);
    app.sessions_loaded(token, Ok(vec![row(100)]), false);
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((1, 2))
    );
    key(&mut app, Key::Ctrl('u'));
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((11, 51))
    );
    burst(&mut app, b"/logs/100.db");
    assert_eq!(app.sessions_request(), None);
    key(&mut app, Key::Enter);
    assert_eq!(app.next_action(), None);
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Open(Some(row(100).id))))
    );
}

#[test]
fn load_more_focuses_the_first_new_filtered_match() {
    use crate::app::{commands::Choice, commands::SESSION_PAGE as N};

    let matching = |i| row(i, "match".into());
    let mut app = TuiApp::new(80, 24);
    app.start_sessions();
    let (token, _) = app.sessions_request().unwrap();
    burst(&mut app, b"match");
    app.sessions_loaded(
        token,
        Ok((0..N)
            .map(|i| {
                if i == 0 {
                    row(i, "skip".into())
                } else {
                    matching(i)
                }
            })
            .collect()),
        true,
    );
    assert_eq!(app.sessions_request(), Some((token, false)));
    app.sessions_loaded(
        token,
        Ok((N..2 * N)
            .map(|i| {
                if i == N {
                    matching(i)
                } else {
                    row(i, "skip".into())
                }
            })
            .collect()),
        true,
    );
    for _ in 0..N {
        key(&mut app, Key::Down);
    }
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .id,
        Choice::MoreSessions
    );
    let hints: String = out
        .shadow()
        .unwrap()
        .cells()
        .iter()
        .map(|cell| cell.ch)
        .collect();
    assert!(
        hints.contains("Enter load more") && !hints.contains("Ctrl+P path"),
        "{hints}"
    );
    key(&mut app, Key::Enter);
    let i = 2 * N;
    app.sessions_loaded(
        token,
        Ok(vec![
            row(i, "skip".into()),
            matching(i + 1),
            matching(i + 2),
        ]),
        false,
    );
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .id,
        Choice::Session(matching(i + 1).id),
    );
}

#[test]
fn branch_drafts_stay_prompts_when_edited_and_can_be_undone() {
    for text in ["/quit", "!echo hello", "  !!echo hello", "//literal"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert("prior draft");
        app.restore_prompt(text);
        key(&mut app, Key::Ctrl('-'));
        assert_eq!(app.ui.composer.text(), "prior draft");
        app.restore_prompt(text);
        burst(&mut app, b" edited\r");
        assert_eq!(
            app.next_action(),
            Some(submit(Intent::Start, &format!("{text} edited")))
        );
    }
}

fn fork_app() -> TuiApp {
    use ion_agent::Notice;
    use ion_ai::{ContentPart, Message, Role};
    use ion_session::{Entry, Record, TurnId, WallMs};

    let mut app = TuiApp::new(80, 24);
    let mut seq = 0u64;
    for (turn, text) in [(1u64, "first prompt"), (2, "second prompt\nsrc/δ.rs")] {
        seq += 1;
        app.notice(Notice::Committed(Record {
            seq: ion_session::Seq(seq),
            entry: Entry::TurnStarted {
                origin: Default::default(),
                turn: TurnId(turn),
                key: None,
                input: Message {
                    role: Role::User,
                    parts: vec![
                        ContentPart::Text(text[..2].into()),
                        ContentPart::Text(text[2..].into()),
                    ],
                },
                wall_ms: WallMs(1),
            },
        }))
        .unwrap();
        seq += 1;
        app.notice(Notice::Committed(Record {
            seq: ion_session::Seq(seq),
            entry: Entry::TurnEnded {
                turn: TurnId(turn),
                outcome: ion_session::TurnOutcome::Completed,
                wall_ms: WallMs(2),
            },
        }))
        .unwrap();
    }
    app.session.active = None;
    app
}

#[test]
fn short_fork_picker_keeps_the_action_or_clear_hint() {
    let mut app = fork_app();
    app.resize(24, 9);
    burst(&mut app, b"/fork\r");
    let screen = |app: &mut TuiApp| {
        let layout = app.dock_layout();
        app.frame(&layout)
            .cells()
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>()
    };
    let first = screen(&mut app);
    assert!(
        first.contains("› second prompt") && first.contains("Enter fork") && first.contains("Esc"),
        "{first}"
    );
    key(&mut app, Key::Char('x'));
    let empty = screen(&mut app);
    assert!(
        empty.contains("Esc clear") && !empty.contains("Enter"),
        "{empty}"
    );
    key(&mut app, Key::Escape);
    assert!(screen(&mut app).contains("› second prompt"));
}

#[test]
fn double_escape_cannot_fork_from_a_partial_replay() {
    let mut app = fork_app();
    app.session.replay_through = ion_session::Seq(5);
    key(&mut app, Key::Escape);
    key(&mut app, Key::Escape);
    assert!(app.session.menu.is_none());
    assert!(
        app.ui
            .status
            .as_deref()
            .unwrap()
            .contains("history is loading")
    );
}

#[test]
fn double_escape_only_arms_on_an_idle_empty_draft() {
    let mut app = fork_app();
    burst(&mut app, b"x\x1b\x1b");
    assert_eq!(app.ui.composer.text(), "x");
    assert!(app.session.menu.is_none());
    key(&mut app, Key::Backspace);
    key(&mut app, Key::Escape);
    assert!(app.session.menu.is_none());
    key(&mut app, Key::Left);
    burst(&mut app, b"\x1b[27;1:1u\x1b[27;1:2u\x1b[27;1:2u");
    assert!(app.session.menu.is_none());
    let mut out = crate::ShadowDiff::new(Vec::new());
    let later = std::time::Instant::now() + std::time::Duration::from_secs(86_400);
    app.render(later, &mut out).unwrap();
    let screen: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
    assert!(screen.contains("Press Esc again to branch"));
    key(&mut app, Key::Escape);
    assert_eq!(
        app.session.menu.as_ref().unwrap().title(),
        "Fork session (2/2)"
    );
    assert_eq!(app.next_action(), None);

    // Dismissing a picker must not count as the first press.
    key(&mut app, Key::Escape);
    key(&mut app, Key::Escape);
    assert!(app.session.menu.is_none());
    app.admitted(ion_session::TurnId(3));
    key(&mut app, Key::Escape);
    assert_eq!(app.next_action(), Some(Action::Interrupt));
    assert!(app.session.armed.is_none());
}

#[test]
fn fork_up_edits_the_previous_prompt() {
    let mut app = fork_app();
    burst(&mut app, b"/fork\r");
    key(&mut app, Key::Up);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Fork(
            crate::ForkTarget {
                seq: ion_session::Seq(1),
                text: "first prompt".into(),
            }
        )))
    );
}

#[test]
fn fork_menu_opens_at_latest_and_returns_matching_target() {
    let mut app = fork_app();
    burst(&mut app, b"/fork\r");
    assert_eq!(
        app.session.menu.as_ref().unwrap().title(),
        "Fork session (2/2)"
    );
    burst(&mut app, "Δ.RS".as_bytes());
    assert_eq!(
        app.session.menu.as_ref().unwrap().title(),
        "Fork session (1/1)"
    );
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    key(&mut app, Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Fork(
            crate::ForkTarget {
                seq: ion_session::Seq(3),
                text: "second prompt\nsrc/δ.rs".into(),
            }
        )))
    );
}

#[test]
fn clone_command_queues_a_clone_when_idle() {
    let mut app = TuiApp::new(80, 24);
    let mut events = Decoder::default().feed(b"/clone\rnext prompt\r").into();
    app.input(&mut events).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::CloneSession))
    );
    assert_eq!(app.next_action(), None);
    app.input(&mut events).unwrap();
    assert_eq!(
        app.next_action(),
        Some(submit(Intent::Start, "next prompt"))
    );
}
