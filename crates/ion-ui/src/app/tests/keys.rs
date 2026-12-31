use std::time::Instant;

use ion_session::TurnId;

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
fn slash_commands_move_to_the_front_of_recall_without_duplicates() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"/settings\r\x03/help\r\x03/sett\t\r\x03");
    assert_eq!(
        app.ui
            .composer
            .history()
            .map(|entry| entry.text())
            .collect::<Vec<_>>(),
        ["/settings", "/help"]
    );
    feed(&mut app, b"draft\x1b[A\x1b[A");
    assert_eq!(app.ui.composer.text(), "/settings");
    feed(&mut app, b"\x1b[A");
    assert_eq!(app.ui.composer.text(), "/help");
    feed(&mut app, b"\x1b[B\x1b[B");
    assert_eq!(app.ui.composer.text(), "draft");
}

#[test]
fn reordering_recall_keeps_the_preview_and_literal_intent() {
    let mut app = TuiApp::new(80, 24);
    let c = &mut app.ui.composer;
    c.remember("/settings".into()).unwrap();
    c.remember_prompt("/settings".into()).unwrap();
    c.remember("newer".into()).unwrap();
    c.key(Key::Up);
    c.key(Key::Up);
    assert!(c.literal());
    c.remember("/settings".into()).unwrap();
    c.key(Key::Down);
    assert_eq!(c.text(), "newer");
    c.key(Key::Down);
    assert_eq!(c.text(), "/settings");
    assert!(!c.literal());
}

#[test]
fn history_search_distinguishes_commands_from_identical_literal_prompts() {
    for command in ["/skill:report now", "/new", "!echo hello"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.remember(command.into()).unwrap();
        app.ui.composer.remember_prompt(command.into()).unwrap();
        feed(&mut app, b"\x12");
        feed(&mut app, command.as_bytes());
        let rows = app.session.menu.as_ref().unwrap().picker.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, format!("Literal · {command}"));
        assert_ne!(rows[0].label, rows[1].label);
    }
}

#[test]
fn history_search_previews_without_dispatch_and_restores_the_parked_draft() {
    let mut app = TuiApp::new(80, 24);
    let mut out = crate::ShadowDiff::new(Vec::new());
    let prompt = format!("!{}\nneedle 界", "long line ".repeat(50));
    app.ui.composer.remember_prompt(prompt.clone()).unwrap();
    app.ui.composer.remember("!echo newer".into()).unwrap();
    app.ui.composer.insert("draft🐈");
    app.ui.composer.key(Key::Left);
    feed(&mut app, b"\x12NEEDLE\r");
    assert!(
        app.session.menu.is_some(),
        "an unpainted selection cannot be confirmed"
    );
    assert_eq!(app.ui.composer.text(), "draft🐈");
    assert!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label
            .contains("needle 界")
    );
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.ui.composer.remember("new arrival".into()).unwrap();
    feed(&mut app, b"\r");
    assert!(app.session.menu.is_none());
    assert_eq!(app.ui.composer.text(), prompt);
    assert!(app.ui.composer.literal());
    assert_eq!(app.next_action(), None);
    // A held key isn't another press. A fresh Enter can send immediately.
    app.step(TermEvent::Repeat(Key::Enter), None).unwrap();
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: prompt
        })
    );
    assert_eq!(
        (app.ui.composer.text(), app.ui.composer.caret()),
        ("draft🐈", 5)
    );
    feed(&mut app, b"\x1f");
    assert!(app.ui.composer.text().is_empty());
}

#[test]
fn edited_recall_blocks_search_before_opening_the_picker() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("previous".into()).unwrap();
    feed(&mut app, b"draft\x1b[A\x1b[A!\x12");
    assert!(app.session.menu.is_none());
    assert_eq!(app.ui.composer.text(), "!previous");
    assert!(app.ui.status.as_deref().unwrap().contains("edited recall"));
    feed(&mut app, b"\x1f\x12");
    assert!(app.session.menu.is_some());
    feed(&mut app, b"\x03\x1b[27u");
    assert_eq!(app.ui.composer.text(), "draft");
}

#[test]
fn search_cancel_and_preview_escape_do_not_steal_completion_or_submit() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("older".into()).unwrap();
    app.ui.composer.remember("@src".into()).unwrap();
    app.ui.composer.insert("draft");
    feed(&mut app, b"\x12\x12");
    assert_eq!(
        app.session.menu.as_ref().unwrap().picker.position(),
        Some((2, 2))
    );
    app.step(TermEvent::Key(Key::Escape), None).unwrap();
    assert_eq!(app.ui.composer.text(), "draft");
    feed(&mut app, b"\x1b[A\x1b[A");
    assert_eq!(app.ui.composer.text(), "@src");
    app.step(TermEvent::Key(Key::End), None).unwrap();
    assert!(app.file_scan().is_none());
    app.step(TermEvent::Key(Key::Escape), None).unwrap();
    assert_eq!(app.ui.composer.text(), "draft");
    assert!(app.next_action().is_none());
}

#[test]
fn startup_preferences_are_independent_of_live_layout_and_auto_compaction() {
    let mut app = TuiApp::new(80, 20);
    let mode = app.mode();
    let mut out = crate::ShadowDiff::new(Vec::new());
    feed(&mut app, b"/settings\rfullscreen");
    app.render(Instant::now(), &mut out).unwrap();
    feed(&mut app, b"\r\x15hints");
    app.render(Instant::now(), &mut out).unwrap();
    feed(&mut app, b"\r");
    let prefs = app.ui_prefs();
    assert!(prefs.default_fullscreen && prefs.compaction_hints && prefs.auto_compact);
    assert_eq!(app.mode(), mode);
    assert_eq!(app.next_action(), Some(Action::SaveUiPrefs(prefs)));
    feed(&mut app, b"\x03");
    app.step(TermEvent::Key(Key::ToggleFullscreen), None)
        .unwrap();
    assert_ne!(app.mode(), mode);
    assert_eq!(app.ui_prefs(), prefs);
    assert_eq!(app.next_action(), None);
}

#[test]
fn settings_filter_accepts_spaces_without_changing_the_selected_tool() {
    let mut app = TuiApp::new(80, 24);
    app.ui.editable_tools.push(crate::ToolSetting::WebSearch);
    feed(&mut app, b"/settings\rweb search\t");
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "web search");
    assert_eq!(menu.picker.selected().unwrap().label, "Web search");
    assert_eq!(app.next_action(), None);
    app.render(Instant::now(), &mut crate::ShadowDiff::new(Vec::new()))
        .unwrap();
    feed(&mut app, b"\r");
    assert!(matches!(app.next_action(), Some(Action::SetTool(_, _))));
    assert_eq!(app.session.menu.as_ref().unwrap().query, "web search");
}

#[test]
fn inline_pages_follow_visual_rows_without_recalling_an_older_prompt() {
    let mut app = TuiApp::new(80, 12);
    app.ui.composer.remember("old".into()).unwrap();
    let draft = format!("{}界界", "x\n".repeat(14));
    app.ui.composer.insert(&draft);
    feed(&mut app, b"\x1b[5~");
    assert_eq!(app.ui.composer.caret(), 19);
    feed(&mut app, b"\x1b[5;5~\x1b[5~\x1b[5~");
    assert_eq!(app.ui.composer.caret(), 1);
    assert_eq!(app.ui.composer.text(), draft);
    feed(&mut app, b"\x1b[6~\x1b[6~\x1b[6;5~");
    assert_eq!(app.ui.composer.caret(), draft.len());
}

#[test]
fn character_jumps_cross_lines_without_editing_or_splitting_graphemes() {
    let mut app = TuiApp::new(80, 24);
    let draft = "a界a\ne\u{301}界";
    app.ui.composer.insert(draft);
    feed(&mut app, "\x1b\x1d界".as_bytes());
    assert_eq!(app.ui.composer.caret(), draft.len() - '界'.len_utf8());
    feed(&mut app, "\x1b[93;7u界".as_bytes());
    assert_eq!(app.ui.composer.caret(), 1);
    feed(&mut app, b"\x1da");
    assert_eq!(app.ui.composer.caret(), "a界".len());
    feed(&mut app, "\x1d\u{301}".as_bytes());
    assert_eq!(app.ui.composer.caret(), "a界".len());
    feed(&mut app, b"\x1b[93;5ue");
    assert_eq!(app.ui.composer.caret(), "a界a\n".len());
    assert_eq!(app.ui.composer.text(), draft);
    feed(&mut app, b"\x1f");
    assert_eq!(app.ui.composer.text(), "");
}

#[test]
fn character_jump_cancels_on_another_chord_paste_or_app_shortcut() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"\x1d\x1b\x1da\x1d\x1b[200~b\x1b[201~c\x1d\x18d");
    assert_eq!(app.ui.composer.text(), "abcd");
    feed(&mut app, b"\x1d\x02X");
    assert_eq!(app.ui.composer.text(), "abcXd");
}

#[test]
fn backslash_enter_inserts_a_newline_at_the_caret_instead_of_submitting() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"!echo a\\b\x02\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "!echo a\nb");
    feed(&mut app, b"\x1f");
    assert_eq!(app.ui.composer.text(), "!echo a\\b");
    feed(&mut app, b"\rX");
    assert_eq!(app.ui.composer.text(), "!echo a\nXb");
}

#[test]
fn held_slash_prompt_is_literal_until_the_first_text_edit() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.hold_prompt("/help");
    feed(&mut app, b"\x02\x06\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/help".into()
        })
    );

    let mut app = TuiApp::new(80, 24);
    app.ui.composer.hold_prompt("/help");
    feed(&mut app, b"x\x7f\r");
    assert!(app.next_action().is_none());
    assert!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .title()
            .starts_with("Shortcuts and commands")
    );
}

#[test]
fn held_slash_prompt_stays_literal_after_cut_or_history_recall() {
    for keys in [b"\x15\x19".as_slice(), b"\x1b[A\x1b[A\x1b[B", b"\x15\x1f"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.remember("older".into()).unwrap();
        app.ui.composer.hold_prompt("/quit");
        feed(&mut app, keys);
        feed(&mut app, b"\r");
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::Start,
                text: "/quit".into(),
            }),
            "{keys:?}"
        );
    }
}

#[test]
fn discarded_paste_never_confirms_the_previous_draft() {
    for failure in [TermEvent::PasteAborted, TermEvent::PasteTooLarge] {
        for draft in ["!!echo partial", "/quit", "incomplete prompt"] {
            let mut app = TuiApp::new(80, 24);
            app.ui.composer.insert(draft);
            app.step(failure.clone(), None).unwrap();
            app.step(TermEvent::Resize(100, 30), None).unwrap();
            feed(&mut app, b"\x1b[C\r\x1b[D\x1b[C\r\x1b[13;3u");
            assert_eq!(app.next_action(), None, "{draft}");
            assert_eq!(app.ui.composer.text(), draft);
            app.step(TermEvent::Paste(" fixed".into()), None).unwrap();
            feed(&mut app, b"\r");
            if draft != "/quit" {
                assert!(app.next_action().is_some());
            }
        }
    }
}

#[test]
fn ignored_paste_cannot_rearm_a_picker_after_a_discard() {
    use crate::app::commands::{Choice, MenuScreen};

    let mut app = TuiApp::new(80, 24);
    app.open_menu(
        MenuScreen::Logout,
        ["first", "second"]
            .map(|id| crate::PickerRow {
                id: Choice::Logout(id.into()),
                label: id.into(),
                available: true,
            })
            .into(),
        None,
    );
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.step(TermEvent::PasteAborted, None).unwrap();
    for text in ["", "\x01"] {
        app.step(TermEvent::Paste(text.into()), None).unwrap();
        app.render(Instant::now(), &mut out).unwrap();
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None);
    }
    app.step(TermEvent::Paste("second".into()), None).unwrap();
    app.render(Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    assert_eq!(app.next_action(), Some(Action::Logout("second".into())));
}

#[test]
fn discarded_paste_stays_with_the_draft_under_history() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("previous".into()).unwrap();
    app.ui.composer.insert("!!echo partial");
    app.step(TermEvent::PasteAborted, None).unwrap();
    feed(&mut app, b"\x1b[A\x1b[A");
    assert_eq!(app.ui.composer.text(), "previous");
    feed(&mut app, b"\x1b[27u\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "!!echo partial");
    feed(&mut app, b"-edited\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Shell("!!echo partial-edited".into()))
    );
}

#[test]
fn repeated_enter_in_history_only_recalls_the_entry() {
    for text in ["previous prompt", "!!echo previous", "/quit"] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.remember(text.into()).unwrap();
        feed(&mut app, b"unsent\x12");
        let mut out = crate::ShadowDiff::new(Vec::new());
        app.render(Instant::now(), &mut out).unwrap();
        let mut events = Decoder::default().feed(b"\r\r").into();
        app.input(&mut events).unwrap();
        assert!(events.is_empty());
        app.step(TermEvent::Resize(90, 28), None).unwrap();
        app.input(&mut Decoder::default().feed(b"\x1b[200~\x1b[201~\r").into())
            .unwrap();
        assert_eq!(app.ui.composer.text(), text);
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn repeated_enter_on_a_recall_never_submits_the_parked_draft() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("previous".into()).unwrap();
    feed(&mut app, b"unsent\x1b[A\x1b[A");
    let mut events = Decoder::default().feed(b"\r\r").into();
    app.input(&mut events).unwrap();
    assert_eq!(app.ui.composer.text(), "unsent");
    assert!(matches!(app.next_action(), Some(Action::Submit { text, .. }) if text == "previous"));
    assert_eq!(app.session.pending.len(), 0);
}

#[test]
fn empty_recall_cannot_exit_over_a_hidden_draft() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("previous".into()).unwrap();
    feed(&mut app, b"unsent\x1b[A\x1b[A");
    assert_eq!(app.ui.composer.text(), "previous");
    feed(&mut app, b"\x03\x04");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "unsent");
}

#[test]
fn buffered_escape_cancels_enter_at_the_input_batch_boundary() {
    for prefix in ["!", ""] {
        let mut app = TuiApp::new(80, 24);
        let draft = format!(
            "{prefix}{}",
            "x".repeat(crate::FrameScheduler::INPUT_BATCH - 1 - prefix.len())
        );
        let mut events = crate::Decoder::default()
            .feed(format!("{draft}\r\x1b[27u").as_bytes())
            .into();
        app.input(&mut events).unwrap();
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), draft);
        assert!(!app.busy());
    }
}

#[test]
fn busy_compact_leaves_steering_followups_and_stop_with_the_turn() {
    use crate::app::turns::{Phase, Queued};

    let mut app = TuiApp::new(80, 24);
    app.activate(TurnId(1));
    feed(&mut app, b"steer\rnext\x1b[13;3u/compact keep details\r");
    assert_eq!(app.phase(), Phase::Running);
    assert_eq!(app.next_action(), None);
    assert!(app.ui.status.as_deref().unwrap().contains("turn is active"));
    assert!(matches!(
        app.queue().collect::<Vec<_>>().as_slice(),
        [Queued::Steer("steer"), Queued::FollowUp("next")]
    ));
    app.key(Key::Escape);
    assert_eq!(app.next_action(), Some(Action::Interrupt));
    assert_eq!(app.composer().text(), "steer\n\nnext");
}

#[test]
fn same_batch_stop_cancels_queued_compaction_without_exiting() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("/compact");
    let mut events = [TermEvent::Key(Key::Enter), TermEvent::Key(Key::Escape)].into();
    app.input(&mut events).unwrap();
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.status.as_deref(), Some("Compaction cancelled"));
    assert!(!app.busy());
}

#[test]
fn ctrl_c_stops_active_work_without_clearing_or_arming_quit() {
    for compacting in [false, true] {
        let mut app = TuiApp::new(80, 24);
        app.activate(ion_session::TurnId(1));
        app.set_compacting(compacting);
        feed(&mut app, b"steer\rnext\x1b[13;3udraft\x03");
        assert_eq!(app.queued(), 0);
        assert_eq!(app.ui.composer.text(), "steer\n\nnext\n\ndraft");
        assert_eq!(app.next_action(), Some(Action::Interrupt));
        feed(&mut app, b"\x03\x03\r");
        assert_eq!(app.queued(), 0);
        assert!(app.session.armed.is_none());
        assert!(app.next_action().is_none());
        assert_eq!(app.ui.composer.text(), "steer\n\nnext\n\ndraft");
    }
}

#[test]
fn idle_quit_expires_even_without_another_key() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"draft\x03");
    let mut out = crate::ShadowDiff::new(Vec::new());
    let now = std::time::Instant::now();
    for secs in [0, 2, 3] {
        app.render(now + std::time::Duration::from_secs(secs), &mut out)
            .unwrap();
        let screen: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
        assert_eq!(screen.contains("Press Ctrl+C again to quit"), secs < 3);
        assert_eq!(screen.contains("Draft cleared"), secs < 3);
    }
    feed(&mut app, b"\x03");
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\x03");
    assert_eq!(app.next_action(), Some(Action::Exit));
}

#[test]
fn intervening_input_disarms_even_when_the_editor_ignores_it() {
    for key in [Key::Ctrl('c'), Key::Escape] {
        for other in [
            TermEvent::Key(Key::Left),
            TermEvent::Key(Key::Ctrl('-')),
            TermEvent::Paste(String::new()),
            TermEvent::PasteAborted,
            TermEvent::PasteTooLarge,
            TermEvent::MouseWheel(1),
            TermEvent::Resize(22, 18),
        ] {
            let mut app = TuiApp::new(80, 24);
            app.step(TermEvent::Key(key), None).unwrap();
            assert!(app.session.armed.is_some());
            app.step(other, None).unwrap();
            assert!(app.session.armed.is_none());
            if key == Key::Escape && app.session.warning.is_some() {
                // A discarded paste needs a dismissal, not a branch.
                app.step(TermEvent::Key(key), None).unwrap();
                assert!(app.session.armed.is_none() && app.session.warning.is_none());
            }
            app.step(TermEvent::Key(key), None).unwrap();
            assert!(app.session.armed.is_some());
            assert_eq!(app.next_action(), None);
            app.set_mode(crate::Mode::Viewer);
            assert!(app.session.armed.is_none());
        }
    }
    let mut app = TuiApp::new(22, 18);
    feed(&mut app, b"\x03\x1b[27u\x03");
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\x03");
    assert_eq!(app.next_action(), Some(Action::Exit));
}

#[test]
fn orchestration_controls_are_not_terminal_commands() {
    for draft in [
        "/inbox",
        "/tasks",
        "/agents",
        "/agents steer run correction",
        "/agents stop run",
    ] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert(draft);
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None);
        assert!(app.session.menu.is_none());
        assert_eq!(app.ui.composer.text(), draft);
        assert!(app.ui.status.unwrap().starts_with("Unknown command"));
    }
}

#[test]
fn unexpected_arguments_never_execute_a_command_or_discard_the_draft() {
    for draft in [
        "/quit later",
        "  /new\nkeep this",
        "/clone name",
        "/reload now",
        "/copy last",
        "/commands send 00000000-0000-0000-0000-000000000000 line",
    ] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert(draft);
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None, "{draft}");
        assert_eq!(app.ui.composer.text(), draft);
        assert!(
            app.ui
                .status
                .as_deref()
                .unwrap()
                .contains("takes no arguments")
        );
    }
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"/quit  \r");
    assert_eq!(app.next_action(), Some(Action::Exit));
}

#[test]
fn mandatory_thinking_never_offers_off() {
    use ion_ai::Effort;

    let mut app = TuiApp::new(80, 24);
    app.session.snapshot.meta.efforts = [Effort::Low, Effort::High].into_iter().collect();
    feed(&mut app, b"/thinking off\r");
    assert_eq!(app.next_action(), None);
    assert!(
        app.ui
            .status
            .as_deref()
            .unwrap()
            .ends_with("Available: default, low, high")
    );
    app.key(Key::ShiftTab);
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 3);
    assert_eq!(app.next_action(), None);
    // The shortcut is a confirmation, even when it advances the cursor.
    app.key(Key::ShiftTab);
    assert_eq!(app.next_action(), None);
    app.render(Instant::now(), &mut crate::ShadowDiff::new(Vec::new()))
        .unwrap();
    app.key(Key::ShiftTab);
    assert_eq!(app.next_action(), Some(Action::Think(Some(Effort::Low))));
    assert!(app.session.menu.is_none());
}

#[test]
fn reasoning_picker_and_direct_input_share_route_efforts() {
    use ion_ai::Effort;

    let mut app = TuiApp::new(80, 24);
    app.session.snapshot.meta.efforts = [
        Effort::Off,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
    ]
    .into_iter()
    .collect();
    feed(&mut app, b"/thinking off\r");
    assert_eq!(app.next_action(), Some(Action::Think(Some(Effort::Off))));
    feed(&mut app, b"/thinking XHigh\r");
    assert_eq!(app.next_action(), Some(Action::Think(Some(Effort::XHigh))));
    for input in ["minimal", "extra"] {
        feed(&mut app, format!("/thinking {input}\r").as_bytes());
        assert!(app.next_action().is_none());
        let status = app.ui.status.as_deref().unwrap();
        assert!(status.contains("unsupported"), "{status}");
        assert!(
            status.ends_with("default, off, low, medium, high, xhigh"),
            "{status}"
        );
    }
    app.ui.composer.insert("keep draft");
    app.key(Key::ShiftTab);
    assert!(app.session.menu.is_some());
    app.key(Key::Down);
    app.key(Key::Escape);
    assert!(app.session.menu.is_none());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "keep draft");
    app.key(Key::Ctrl('u'));
    feed(&mut app, b"/thinking\r");
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 6);
    for label in ["default", "off", "low", "medium", "high", "xhigh"] {
        let row = app
            .session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap();
        assert_eq!(row.label, label);
        app.key(Key::Down);
    }
}

#[test]
fn no_thinking_levels_gives_feedback_without_a_cycle_picker() {
    for efforts in [
        std::iter::empty().collect(),
        [ion_ai::Effort::Off].into_iter().collect(),
    ] {
        let mut app = TuiApp::new(52, 20);
        app.session.snapshot.meta.efforts = efforts;
        app.key(Key::ShiftTab);
        assert!(app.session.menu.is_none());
        assert_eq!(
            app.ui.status.as_deref(),
            Some("This model has no configurable thinking levels")
        );
    }
}

#[test]
fn navigated_thinking_picker_confirms_the_highlight_instead_of_cycling() {
    let mut app = TuiApp::new(52, 20);
    app.session.snapshot.meta.efforts = [ion_ai::Effort::High].into_iter().collect();
    feed(&mut app, b"\x1b[Z\x1b[B");
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let layout = app.dock_layout();
    let screen: String = app
        .frame(&layout)
        .cells()
        .iter()
        .map(|cell| cell.ch)
        .collect();
    assert!(
        screen.contains("Enter select")
            && screen.contains("Ctrl+S save default")
            && screen.contains("Shift+Tab select"),
        "{screen}"
    );
    feed(&mut app, b"\x1b[Z");
    assert!(app.session.menu.is_none());
    assert_eq!(
        app.next_action(),
        Some(Action::Think(Some(ion_ai::Effort::High)))
    );
}

#[test]
fn help_shows_draft_aliases_and_contextual_actions() {
    let mut app = TuiApp::new(100, 24);
    feed(&mut app, b"/help\r");
    let rows = app.session.menu.as_ref().unwrap().picker.rows();
    for hint in [
        "Ctrl+Shift+P / Alt+P · Previous model",
        "Ctrl+L again for providers",
        "Shift+Tab · Thinking: press again to cycle, or confirm after moving",
        "/model: Enter · Use saved defaults or choose available options",
        "/model: → · Choose thinking effort and speed",
        "/model: Tab / Ctrl+P · Toggle provider filter menu",
        "Alt+I · Attach or remove a local image; Alt+S sends with text",
        "/resume: Ctrl+S · Sort",
        "/model: Ctrl+S · Pin or unpin",
        "/resume · Browse saved sessions",
        "/speed · Choose speed or set a model default",
        "Alt+R · Answer a pending question or review an action",
    ] {
        assert!(rows.iter().any(|row| row.label.contains(hint)), "{hint}");
    }
}

#[test]
fn picker_word_delete_keeps_whitespace_clusters_whole() {
    use crate::app::commands::MenuScreen;

    let mut app = TuiApp::new(80, 24);
    app.open_menu(MenuScreen::Prompts, vec![], None);
    for separator in ["  ", "\u{600} ", " \u{301}"] {
        app.step(TermEvent::Paste(format!("keep.me{separator}last  ")), None)
            .unwrap();
        app.key(Key::Ctrl('w'));
        assert_eq!(app.session.menu.as_ref().unwrap().query, "keep.me");
        app.key(Key::Ctrl('w'));
        assert_eq!(app.session.menu.as_ref().unwrap().query, "");
    }
}

#[test]
fn image_path_backspace_removes_one_visible_character() {
    use crate::app::attachment::Attachment;

    for suffix in ["e\u{301}", "👍🏽", "👩‍💻", "🇯🇵", "界"] {
        let mut app = TuiApp::new(80, 24);
        feed(&mut app, b"draft\x1biicon");
        feed(&mut app, suffix.as_bytes());
        feed(&mut app, b"\x7f.png\r");
        assert_eq!(app.next_action(), Some(Action::AttachImage));
        assert!(
            matches!(&app.session.attachment, Some(Attachment::Path { text, .. }) if text == "icon.png"),
            "{suffix}"
        );
        assert_eq!(app.ui.composer.text(), "draft");
    }
}

#[test]
fn image_path_paste_accepts_line_endings_and_rejects_bad_edits_atomically() {
    use crate::{TermEvent, app::attachment::Attachment};
    for ending in ["\r", "\n", "\r\n"] {
        let mut app = TuiApp::new(80, 24);
        feed(&mut app, b"\x1bidir/");
        app.step(TermEvent::Paste(format!("photo.png{ending}")), None)
            .unwrap();
        assert!(app.ui.status.is_none());
        for event in [
            TermEvent::Paste("a\nb".into()),
            TermEvent::Paste("\r\n".into()),
            TermEvent::Paste("x".repeat(4096)),
            TermEvent::PasteTooLarge,
            TermEvent::PasteAborted,
        ] {
            app.step(event, None).unwrap();
            feed(&mut app, b"\x1b[C\r\r");
            assert_eq!(app.next_action(), None);
            assert!(
                matches!(&app.session.attachment, Some(Attachment::Path { text: p, rejected: true }) if p == "dir/photo.png")
            );
            feed(&mut app, b"\x7fg");
        }
        feed(&mut app, b"\r");
        assert_eq!(app.next_action(), Some(Action::AttachImage));
    }
}

#[test]
fn image_path_edits_cannot_clear_a_rejected_prompt_paste() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("draft");
    app.step(TermEvent::PasteTooLarge, None).unwrap();
    feed(&mut app, b"\x1biphoto.png\r");
    assert_eq!(app.next_action(), Some(Action::AttachImage));
    feed(&mut app, b"\x1bi\r");
    assert_eq!(app.next_action(), None);
    assert!(app.ui.composer.paste_discarded());
}

#[test]
fn image_keys_own_the_draft_until_removal_and_require_visible_review() {
    use crate::app::attachment::Attachment;
    let mut app = TuiApp::new(20, 12);
    feed(&mut app, b"draft\x1biwrong\x15photo.png\r");
    assert_eq!(app.next_action(), Some(Action::AttachImage));
    assert!(
        matches!(&app.session.attachment, Some(Attachment::Path { text: p, rejected: false }) if p == "photo.png")
    );
    app.session.attachment = Some(Attachment::Ready {
        path: "photo.png".into(),
        image: ion_ai::ImageData {
            media_type: "image/png".into(),
            data_b64: String::new(),
        },
        model: ion_ai::ModelRef {
            provider: ion_ai::ProviderId("fixture".into()),
            model: ion_ai::ModelId("model".into()),
        },
        review: Default::default(),
    });
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    feed(&mut app, b"\r\x1bs\x0c\x0e");
    assert_eq!(app.next_action(), None);
    assert!(app.session.menu.is_none());
    for w in (22..=42).rev() {
        app.step(TermEvent::Resize(w, 12), None).unwrap();
        feed(&mut app, b"\x1bs");
        assert_eq!(app.next_action(), None);
        app.render(std::time::Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        let screen: String = frame.cells().iter().map(|cell| cell.ch).collect();
        let reviewed =
            screen.contains("photo.png · Alt+S") || screen.contains("photo.png Alt+S send");
        assert!(reviewed, "{w}: {screen}");
        assert_eq!(screen.contains("widen"), !reviewed, "{w}: {screen}");
        feed(&mut app, b"\x1bs");
        assert_eq!(
            app.session.actions.pop_front(),
            reviewed.then_some(Action::SendImage),
            "width {w}"
        );
    }
    feed(&mut app, b"\x1bi");
    assert!(app.session.attachment.is_none());
    assert_eq!(app.ui.composer.text(), "draft");
}

#[test]
fn handoff_requires_a_choice_after_the_opening_enter() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"/agent lab\r");
    assert_eq!(app.next_action(), Some(Action::Agent("lab".into(), None)));
    let target = crate::Destination {
        connection: None,
        id: "lab/one".into(),
        owner: Some("peer".into()),
        options: Default::default(),
    };
    app.offer_handoff(target.clone(), "excerpt".into(), None);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\x1b[H");
    for h in [2, 3] {
        app.resize(80, h);
        app.render(Instant::now(), &mut out).unwrap();
        feed(&mut app, b"\r");
        assert_eq!(app.next_action(), None);
    }
    app.resize(80, 5);
    app.render(Instant::now(), &mut out).unwrap();
    let screen: String = out.shadow().unwrap().cells().iter().map(|c| c.ch).collect();
    assert!(
        screen.contains("lab/one") && screen.contains("same workspace"),
        "{screen}"
    );
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Navigate(crate::Navigation::Handoff(
            target,
            Some("excerpt".into())
        )))
    );
}

#[test]
fn model_keys_keep_draft_and_distinguish_directions() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"original\x0c");
    assert_eq!(app.ui.composer.text(), "original");
    assert_eq!(app.session.menu.as_ref().unwrap().query, "");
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
        assert_eq!(app.ui.composer.text(), "original");
    }
    app.ui.composer.clear();
    feed(&mut app, b"/model qwen\r");
    assert_eq!(app.next_action(), Some(Action::FindModel("qwen".into())));
    assert!(app.ui.composer.text().is_empty());
}

#[test]
fn ctrl_t_belongs_to_the_open_picker_and_returns_to_the_global_toggle() {
    let mut app = TuiApp::new(80, 24);
    assert!(!app.ui.thinking);
    feed(&mut app, b"\x0c");
    assert!(app.session.menu.is_some());
    feed(&mut app, b"\x14");
    assert!(app.session.menu.is_some(), "the picker keeps ownership");
    assert!(!app.ui.thinking, "Ctrl+T must not leak through the picker");
    assert!(app.session.actions.is_empty());
    assert_eq!(app.ui.composer.text(), "");
    // A lone ESC reaches dispatch through the terminal loop's escape deadline.
    let mut decoder = Decoder::default();
    for event in decoder
        .feed(b"\x1b")
        .into_iter()
        .chain(decoder.expire_escape())
    {
        app.step(event, None).unwrap();
    }
    assert!(app.session.menu.is_none());
    feed(&mut app, b"\x14");
    assert!(app.ui.thinking);
    assert!(matches!(app.next_action(), Some(Action::SaveUiPrefs(_))));
}

#[test]
fn ctrl_b_f_d_move_and_delete_graphemes_without_exiting_busy() {
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, "a👩‍💻z\x02\x02\x06\x02\x04".as_bytes());
    assert_eq!(app.ui.composer.text(), "az");
    assert_eq!(app.ui.composer.caret(), 1);
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\x06\x04");
    assert_eq!(app.ui.composer.text(), "az");
    assert_eq!(app.next_action(), None);
    app.ui.composer.clear();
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
        app.ui.composer.insert("draft");
        feed(&mut app, bytes);
        assert_eq!(app.ui.composer.text(), "steer\n\nfollow-up\n\ndraft");
        assert_eq!(app.session.active, Some(turn));
        assert!(app.session.pending.len() == 0);
        assert_eq!(app.next_action(), None);
    }
    let mut app = TuiApp::new(80, 24);
    app.queue_prompt("first".into(), false);
    assert!(app.next_action().is_some());
    app.queue_prompt("pending steer".into(), false);
    app.queue_prompt("follow-up".into(), true);
    app.step(TermEvent::Key(Key::AltUp), None).unwrap();
    assert_eq!(app.ui.composer.text(), "pending steer\n\nfollow-up");
    assert!(app.session.pending.len() == 0);
    assert!(app.next_action().is_none());
}
