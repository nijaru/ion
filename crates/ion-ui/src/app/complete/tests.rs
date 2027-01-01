use std::{cell::Cell, io, time::Instant};

use ion_agent::SessionSettings;
use ion_session::TurnId;

use super::*;
use crate::{Action, Decoder, Intent, Mode, ShadowDiff, TermEvent};

fn feed(app: &mut TuiApp, bytes: &[u8]) {
    let mut dec = Decoder::default();
    let mut events = dec.feed(bytes);
    for event in dec.expire_escape() {
        events.push(event);
    }
    app.input(&mut events.into()).unwrap();
}

fn paint(app: &mut TuiApp, out: &mut ShadowDiff<impl io::Write>) {
    app.render(Instant::now(), out).unwrap();
}

#[test]
fn slash_filters_paints_completes_and_executes() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("old prompt".into()).unwrap();

    feed(&mut app, b"/");
    assert_eq!(app.session.complete.len(), 6);
    feed(&mut app, b"m\x1b[A\x1b[B");
    assert_eq!(app.ui.composer.text(), "/m");
    assert!(app.session.complete.len() > 1);

    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let row = frame
        .cells()
        .chunks(80)
        .find(|row| row[1].ch == '›')
        .unwrap();
    let text: String = row.iter().map(|c| c.ch).collect();
    assert!(text.starts_with(" › /model ") && text.contains("Choose a model (Ctrl+L)"));
    assert_eq!(row[3].style, crate::view::style::SELECT);
    assert!(row.iter().find(|cell| cell.ch == 'C').unwrap().style.dim);

    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "/model ");
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    assert!(app.session.menu.is_some());
    feed(&mut app, b"\x1b");

    feed(&mut app, b"/th\x1b[9u");
    assert_eq!(app.ui.composer.text(), "/thinking ");
    assert_eq!(app.session.complete.len(), 0);
    feed(&mut app, b"high\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Think(Some(ion_ai::Effort::High)))
    );

    feed(&mut app, b"/set\t");
    assert_eq!(app.ui.composer.text(), "/settings ");
    assert_eq!(app.ui.composer.caret(), "/settings ".len());
    feed(&mut app, b"\r");
    assert!(app.session.menu.is_some());
    feed(&mut app, b"\x1b");

    feed(&mut app, b"/co\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "/compact ");
    paint(&mut app, &mut out);
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), Some(Action::Compact(None)));
    app.session.manual_compact = crate::app::turns::ManualCompact::Idle;
    feed(&mut app, b"//model");
    assert_eq!(app.session.complete.len(), 0);
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/model".into()
        })
    );
}

#[test]
fn live_efforts_replace_open_thinking_choices_and_cached_arguments() {
    use ion_ai::Effort;
    let meta = |level| crate::ModelMeta {
        efforts: [level].into_iter().collect(),
        ..Default::default()
    };
    let mut app = TuiApp::new(80, 24);
    app.set_model_meta(meta(Effort::Low));
    feed(&mut app, b"/thinking\r");
    feed(&mut app, b"\x1b[B");
    let mut out = ShadowDiff::new(Vec::new());
    paint(&mut app, &mut out);
    app.set_model_meta(meta(Effort::High));
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    let picker = &app.session.menu.as_ref().unwrap().picker;
    assert_eq!(picker.rows()[1].label, "high");
    assert!(picker.selected().is_none());
    feed(&mut app, b"\x03");
    feed(&mut app, b"/thinking ");
    app.sync_arguments(&());
    assert_eq!(app.session.complete.args.matches, ["default", "high"]);
    app.set_model_meta(meta(Effort::Low));
    assert!(app.session.complete.needs_arguments());
    app.sync_arguments(&());
    assert_eq!(app.session.complete.args.matches, ["default", "low"]);
    feed(&mut app, b"\x1b[B\t");
    assert_eq!(app.composer().text(), "/thinking low ");
}

#[test]
fn hidden_popup_keys_fall_through_even_before_resize_paints() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        let mut out = ShadowDiff::new(Vec::new());
        feed(&mut app, b"/m");
        app.render(Instant::now(), &mut out).unwrap();
        app.step(TermEvent::Resize(80, 4), None).unwrap();

        feed(&mut app, b"\t\x1b[A");
        assert_eq!(app.ui.composer.text(), "/m");
        assert_eq!(app.ui.composer.caret(), 0);
        feed(&mut app, b"\x1b[B");
        assert_eq!(app.ui.composer.caret(), 2);
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        assert_eq!(frame.cursor(), Some((3, 1)));
        assert!(row(frame, 0).starts_with('─'));
        assert!(row(frame, 1).starts_with(" /m "));
        assert!(row(frame, 3).trim().is_empty());

        feed(&mut app, b"\r");
        assert_eq!(app.next_action(), None);
        assert!(
            app.ui
                .status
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
    app.ui.status = Some("no spare status row".into());
    feed(&mut app, b"/");
    app.render(Instant::now(), &mut out).unwrap();
    assert_eq!(app.ui.size.1 - app.dock_layout().live.start, 6);
    let frame = out.shadow().unwrap();
    assert!(row(frame, 2).starts_with(" /"));
    assert!(row(frame, 3).starts_with('─'));
    assert!(row(frame, 4).starts_with(" › /model"));
    assert!(row(frame, 5).starts_with("   /agent"));

    feed(&mut app, b"\x1b[B\x1b[B\x1b[B");
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    assert!(row(frame, 4).starts_with("   /thinking"));
    assert!(row(frame, 5).starts_with(" › /speed"));
    feed(&mut app, b"\x1b[A");
    app.render(Instant::now(), &mut out).unwrap();
    assert!(row(out.shadow().unwrap(), 4).starts_with(" › /thinking"));
    feed(&mut app, b"\x1b[B\x1b[B\r");
    assert!(app.session.menu.is_none());
    assert_eq!(app.ui.composer.text().trim(), "/settings");
    feed(&mut app, b"\r");
    assert!(app.session.menu.is_some());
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
    feed(&mut app, b"/m\x1b");
    assert_eq!(app.ui.composer.text(), "/m");
    assert_eq!(app.session.complete.len(), 0);
    assert_eq!(app.next_action(), None);
    assert_eq!(app.session.active, Some(turn));
    feed(&mut app, b"o");
    assert_eq!(app.session.complete.len(), 2); // /model and /selected-models
}

fn file_app() -> TuiApp {
    let mut app = TuiApp::new(80, 24);
    app.session.snapshot.settings = Some(SessionSettings {
        model: ion_ai::ModelRef {
            model: ion_ai::ModelId("model".into()),
            provider: ion_ai::ProviderId("test".into()),
        },
        effort: None,
        cwd: "workspace".into(),
        context_window: None,
        context_tokens: None,
        auto_compact: false,
        model_available: true,
        peer_id: None,
        quota: None,
        compaction_model: None,
        compaction_available: true,
    });
    app
}

fn template_app() -> TuiApp {
    use ion_harness::templates::{Discovery, Template};
    let mut app = file_app();
    app.update_complete();
    app.set_templates(Discovery {
        templates: vec![
            Template::parse("quit", "shadow").unwrap(),
            Template::parse("Quit", "case matters").unwrap(),
            Template::parse(
                "review",
                "---\ndescription: Check the diff\nargument-hint: '[focus]'\n---\n/quit ${1:-$2}",
            )
            .unwrap(),
            Template::parse("review-more", "!other").unwrap(),
            Template::parse("repeat", "$1$1").unwrap(),
        ],
        warning: None,
    });
    app
}

#[test]
fn template_completion_is_advisory_and_only_exact_names_submit() {
    let mut app = template_app();
    feed(&mut app, b"/rvw");
    let mut out = ShadowDiff::new(Vec::new());
    paint(&mut app, &mut out);
    let frame = out.shadow().unwrap();
    let screen = (0..24)
        .map(|i| row(frame, i))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen.contains("/review [focus]") && screen.contains("Check the diff"),
        "{screen}"
    );
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "/review ");
    assert_eq!(app.next_action(), None);
    feed(&mut app, b"\x7f\x1b[B\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/quit $2".into()
        })
    );
    assert_eq!(app.session.pending.invocation.as_deref(), Some("/review"));

    let mut app = template_app();
    feed(&mut app, b"/quit\r");
    assert_eq!(app.next_action(), Some(Action::Exit));
    let mut app = template_app();
    feed(&mut app, b"/rev task\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "/rev task");
}

#[test]
fn tab_keeps_an_exact_case_sensitive_template_even_beside_a_builtin() {
    let mut app = template_app();
    feed(&mut app, b"/Quit\t");
    assert_eq!(app.ui.composer.text(), "/Quit ");
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "case matters".into(),
        })
    );
}

#[test]
fn repeated_enter_on_a_template_prefix_only_completes() {
    for key in ["\r", "\x1b[13;3u"] {
        let mut app = template_app();
        feed(&mut app, format!("/rvw{key}{key}").as_bytes());
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), "/review ");
    }
}

#[test]
fn split_read_repeated_enter_on_template_prefix_only_completes() {
    for key in ["\r", "\x1b[13;3u"] {
        let mut app = template_app();
        feed(&mut app, b"/rvw");
        feed(&mut app, key.as_bytes());
        feed(&mut app, key.as_bytes());
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), "/review ");
    }
}

#[test]
fn workspace_change_retires_painted_template_choices() {
    let mut app = template_app();
    feed(&mut app, b"/prompts\r");
    feed(&mut app, b"focus");
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    app.session.snapshot.settings.as_mut().unwrap().cwd = "other".into();
    app.update_complete();
    feed(&mut app, b"\r");
    assert_eq!(app.ui.composer.text(), "");
    assert_eq!(app.next_action(), None);
}

#[test]
fn template_submit_checks_the_workspace_before_the_next_editor_update() {
    let mut app = template_app();
    feed(&mut app, b"/review now");
    app.session.snapshot.settings.as_mut().unwrap().cwd = "other".into();
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "/review now");
}

#[test]
fn template_arguments_can_span_pastes_but_folded_invocations_stay_literal() {
    let mut app = template_app();
    feed(&mut app, b"/review\n");
    let lines = "notes\n".repeat(15);
    app.step(TermEvent::Paste(format!("'{lines}'")), None)
        .unwrap();
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: format!("/quit {lines}"),
        })
    );
    assert_eq!(
        app.session.pending.invocation,
        Some(format!("/review\n'{lines}'"))
    );

    let mut app = template_app();
    let draft = format!("/review {lines}");
    app.step(TermEvent::Paste(draft.clone()), None).unwrap();
    assert!(app.ui.composer.literal());
    feed(&mut app, b"\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: draft,
        })
    );
    assert!(app.session.pending.invocation.is_none());
}

#[test]
fn recalled_picker_parks_the_underlying_draft_even_after_editing_and_sending() {
    let mut app = template_app();
    let mut out = ShadowDiff::new(Vec::new());
    app.ui.composer.remember("/prompts".into()).unwrap();
    app.ui.composer.insert("my draft");
    app.ui.composer.key(Key::Home);
    feed(&mut app, b"\x1b[A\r");
    feed(&mut app, b"FOCUS");
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.picker.len(), 1);
    assert!(
        menu.picker
            .selected()
            .unwrap()
            .label
            .contains("/review [focus]")
    );
    paint(&mut app, &mut out);
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "/review ");
    feed(&mut app, b"'two words'\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/quit two words".into()
        })
    );
    assert_eq!(app.ui.composer.text(), "my draft");
    assert_eq!(app.ui.composer.caret(), 0);
}

#[test]
fn invalid_or_blocked_expansions_and_workspace_changes_leave_the_invocation_editable() {
    let mut app = template_app();
    for draft in [
        "/repeat".to_owned(),
        format!("/repeat {}", "x".repeat(524_289)),
    ] {
        app.ui.composer.insert(&draft);
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.take(), draft);
        assert!(
            app.ui
                .status
                .as_deref()
                .unwrap()
                .starts_with("Expanded prompt")
        );
    }
    app.session
        .snapshot
        .settings
        .as_mut()
        .unwrap()
        .model_available = false;
    feed(&mut app, b"/review task\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "/review task");
    let settings = app.session.snapshot.settings.as_mut().unwrap();
    settings.cwd = "other".into();
    settings.model_available = true;
    app.update_complete();
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "/review task");
    assert!(app.ui.status.unwrap().contains("Unknown command"));
}

#[test]
fn queued_template_withdrawal_restores_the_command_not_the_shell_like_expansion() {
    let mut app = template_app();
    app.admitted(TurnId(1));
    app.session.operator = true;
    feed(&mut app, b"/review-more\r");
    assert_eq!(app.ui.composer.text(), "/review-more");
    assert!(app.queue().next().is_none());
    feed(&mut app, b"\x1b[13;3u");
    assert_eq!(app.queue().next().unwrap().preview(80).1, "/review-more");
    feed(&mut app, b"\x1b[1;3A");
    assert_eq!(app.ui.composer.text(), "/review-more");
    assert!(!app.ui.composer.literal());
    assert_eq!(app.next_action(), None);
}

#[test]
fn pump_confirms_only_the_file_shown_after_returning_from_find() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = file_app();
        app.set_mode(mode);
        let mut out = ShadowDiff::new(Vec::new());
        let log = "line 界\n".repeat(12);
        app.step(TermEvent::Paste(log.clone()), None).unwrap();
        feed(&mut app, b" @ru");
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["Run.rs".into()]);
        app.pump(&mut Default::default(), Instant::now(), &mut out)
            .unwrap();
        app.step(TermEvent::Key(Key::CtrlShift('f')), None).unwrap();
        let mut tab = [TermEvent::Key(Key::Tab)].into();
        assert!(!app.confirming(&tab), "Find cannot confirm a parked file");
        app.step(TermEvent::Resize(48, 17), None).unwrap();
        app.step(TermEvent::Key(Key::Escape), None).unwrap();
        assert_eq!(app.mode(), mode);
        app.pump(&mut Default::default(), Instant::now(), &mut out)
            .unwrap();
        let frame = out.shadow().unwrap();
        let screen = (0..usize::from(frame.size().1))
            .map(|i| row(frame, i).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let header = if mode == Mode::Fullscreen {
            concat!(" ion v", env!("CARGO_PKG_VERSION"))
        } else {
            ""
        };
        let rule = "─".repeat(48);
        assert_eq!(
            screen,
            format!(
                "{header}{}{rule}\n [Paste · 12 lines] @ru\n{rule}\n › Run.rs\n                  manual · test/model · default",
                "\n".repeat(12)
            )
        );
        app.pump(&mut tab, Instant::now(), &mut out).unwrap();
        assert_eq!(app.ui.composer.text(), format!("{log} Run.rs "));
    }
}

#[test]
fn viewer_never_edits_or_confirms_a_covered_picker() {
    let mut app = file_app();
    feed(&mut app, b"/model\r");
    assert!(app.session.menu.is_some());
    app.set_mode(Mode::Viewer);
    app.step(TermEvent::Paste("hidden".into()), None).unwrap();
    assert!(app.session.menu.as_ref().unwrap().query.is_empty());
    assert!(!app.confirming(&[TermEvent::Key(Key::Enter)].into()));
    app.step(TermEvent::Key(Key::Escape), None).unwrap();
    assert_ne!(app.mode(), Mode::Viewer);
    assert!(app.session.menu.is_some());
}

#[test]
fn draft_and_file_choices_share_space_with_a_running_tool_across_resize() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = file_app();
        app.set_mode(mode);
        let turn = TurnId(1);
        app.activate(turn);
        app.queue_prompt("check the result".into(), false);
        app.live(
            turn,
            ion_session::Seq(0),
            ion_session::LiveTail {
                active_tools: vec![ion_session::ActiveTool::new("bash: cargo test")],
                ..Default::default()
            },
        );
        let log = "line 界\n".repeat(12);
        app.step(TermEvent::Paste(log.clone()), None).unwrap();
        feed(&mut app, b" inspect this file");
        feed(&mut app, b" before changing it @src");
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, (0..12).map(|i| format!("src/{i:02}.rs")).collect());
        for (w, h) in [(88, 28), (48, 17), (48, 8), (88, 28)] {
            app.step(TermEvent::Resize(w, h), None).unwrap();
            app.update_live(crate::Paint::Stream);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let screen = (0..usize::from(h))
                .map(|i| row(&frame, i))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(screen.contains("Bash cargo test"), "{screen}");
            assert!(
                row(&frame, usize::from(frame.cursor().unwrap().1)).contains("@src"),
                "{screen}"
            );
            assert_eq!(
                screen.contains("src/00.rs"),
                h > 8 || mode == Mode::Fullscreen,
                "{screen}"
            );
            assert!(screen.contains("[Paste · 12 lines]"), "{screen}");
        }
        feed(&mut app, b"\x1b");
        assert_eq!(app.session.complete.len(), 0);
        assert_eq!(app.next_action(), None);
        assert_eq!(
            app.queue().next().unwrap().preview(80).1,
            "check the result"
        );
        assert_eq!(
            app.ui.composer.text(),
            format!("{log} inspect this file before changing it @src")
        );
    }
}

#[test]
fn compact_completion_pages_use_the_resized_dock_before_paint() {
    let mut app = file_app();
    let turn = TurnId(1);
    app.activate(turn);
    app.live(
        turn,
        ion_session::Seq(0),
        ion_session::LiveTail {
            active_tools: vec![ion_session::ActiveTool::new("bash: cargo test")],
            ..Default::default()
        },
    );
    app.ui.composer.insert("\n\n\n\n\n@src");
    app.step(TermEvent::Resize(110, 14), None).unwrap();
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, (0..12).map(|i| format!("src/{i:02}.rs")).collect());
    app.step(TermEvent::Key(Key::PageDown), None).unwrap();
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert_eq!(layout.input_len(), 2);
    let page = layout.popup_len() - 1; // Position indicator.
    assert_eq!(app.session.complete.selected, page);
    assert!((0..14).any(|y| row(&frame, y).contains(&format!("{}/12", page + 1))));

    // An intervening probe must not replace the pending frame's focus token.
    let mut out = ShadowDiff::new(Vec::new());
    out.paint(frame).unwrap();
    app.dock_layout();
    app.acknowledge_selection(&out);
    assert!(app.session.complete.file_visible());
}

#[test]
fn completion_owns_page_keys_and_wraps_single_steps() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = file_app();
        app.set_mode(mode);
        feed(&mut app, b"/");
        let n = app.session.complete.choices.len();
        let page = app.dock_layout().popup_len() - 1; // Position indicator.
        assert!(page > 0 && page < n);
        feed(&mut app, b"\x1b[6~");
        assert_eq!(app.session.complete.selected, page);
        feed(&mut app, b"\x1b[5~\x1b[A");
        assert_eq!(app.session.complete.selected, n - 1);
        feed(&mut app, b"\x1b[6~");
        assert_eq!(app.session.complete.selected, n - 1);
        feed(&mut app, b"\x1b[B");
        assert_eq!(app.session.complete.selected, 0);
        assert_eq!(app.ui.composer.text(), "/");
        assert!(app.next_action().is_none());
    }
}

impl TuiApp {
    fn files_loaded(&mut self, id: u64, paths: Vec<String>) {
        self.file_scan_loaded(
            id,
            ion_harness::FileMatches {
                paths,
                limited: false,
            },
        );
    }
}

#[test]
fn incomplete_file_scan_discloses_the_limit_and_still_owns_enter() {
    let mut app = file_app();
    feed(&mut app, b"@z");
    let (id, ..) = app.file_scan().unwrap();
    app.file_scan_loaded(
        id,
        ion_harness::FileMatches {
            paths: vec![],
            limited: true,
        },
    );
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 22).contains("Search incomplete. Try @dir/"));
    app.step(TermEvent::Key(Key::Enter), None).unwrap();
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "@z");
}

#[test]
fn loading_and_empty_file_rows_own_enter_until_dismissed() {
    let mut app = file_app();
    feed(&mut app, b"@z");
    let (id, ..) = app.file_scan().unwrap();
    for message in ["Searching files…", "No matching files"] {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        assert_eq!(layout.popup_len(), 1);
        assert!(row(&frame, 22).starts_with(&format!("   {message}")));
        for key in [Key::Up, Key::Down, Key::Tab] {
            assert!(!app.complete_key(key));
        }
        for key in [Key::Enter, Key::AltEnter] {
            app.step(TermEvent::Key(key), None).unwrap();
            assert_eq!(app.next_action(), None, "{message}");
            assert_eq!(app.ui.composer.text(), "@z");
            assert_eq!(app.session.complete.empty_text(), Some(message));
        }
        app.files_loaded(id, vec!["other.rs".into()]);
    }
    feed(&mut app, b"\x1b[27u\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "@z".into()
        })
    );
}

#[test]
fn file_completion_still_owns_enter_when_the_popup_cannot_fit() {
    let mut app = file_app();
    feed(&mut app, b"see @file");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["file.rs".into()]);
    app.step(TermEvent::Resize(12, 1), None).unwrap();
    assert_eq!(app.dock_layout().popup_len(), 0);
    feed(&mut app, b"\r");
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "see @file");
    feed(&mut app, b"\x1b[27u\r");
    assert!(matches!(app.next_action(), Some(Action::Submit { text, .. }) if text == "see @file"));
}

#[test]
fn file_ranking_prefers_basename_path_substring_then_subsequence() {
    let paths = ["src/Run.rs", "run/tool.rs", "a/prerun.txt", "r/u/n.rs"];
    let scores = paths.map(|path| file_score(path, "run").unwrap());
    assert!(scores.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(file_score("src/lib.rs", "run"), None);
}

#[test]
fn scoped_file_completion_ignores_stale_scans_and_quotes_the_full_path() {
    let mut app = file_app();
    feed(&mut app, b"@../outside/");
    let (old, ..) = app.file_scan().unwrap();
    feed(&mut app, b"a");
    let (id, ..) = app.file_scan().unwrap();
    assert_ne!(id, old);
    assert_eq!(app.file_scan().unwrap().2, "../outside/a");
    app.files_loaded(old, vec!["../outside/aaa".into()]);
    assert!(app.session.complete.is_loading());
    app.files_loaded(
        id,
        vec![
            "../outside/nested/alpha file.ts".into(),
            "../outside/nested/zzz.ts".into(),
            "outside/alpha.ts".into(),
        ],
    );
    assert_eq!(app.session.complete.len(), 1);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(
        app.ui.composer.text(),
        "\"../outside/nested/alpha file.ts\" "
    );
}

#[test]
fn shell_drafts_keep_at_arguments_literal() {
    for draft in ["!echo @types", "  !!echo @types"] {
        let mut app = file_app();
        feed(&mut app, draft.as_bytes());
        assert!(app.file_scan().is_none());
        assert_eq!(app.session.complete.len(), 0);
        assert_eq!(app.shell_draft().unwrap().0, "echo @types");
    }
}

#[test]
fn completed_paths_cannot_turn_a_prompt_into_a_command() {
    for path in ["!hello", "/hello"] {
        let mut app = file_app();
        feed(&mut app, b"@hello");
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec![path.into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t\r");
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::Start,
                text: format!("\"{path}\" "),
            })
        );
    }
}

#[test]
fn file_completion_preserves_workspace_paths() {
    for (draft, accepted) in [
        ("@ty", "./@types/global.d.ts "),
        ("@~/", "./~/notes "),
        ("@./src/li", "./src/lib.rs "),
        ("@\"./my f", "\"./my file.txt\" "),
    ] {
        let mut app = file_app();
        feed(&mut app, draft.as_bytes());
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(
            id,
            vec![
                "src/lib.rs".into(),
                "my file.txt".into(),
                "@types/global.d.ts".into(),
                "~/notes".into(),
            ],
        );
        assert_eq!(app.session.complete.len(), 1);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        assert_eq!(app.ui.composer.text(), accepted);
    }
}

#[test]
fn file_completion_replaces_the_full_mid_draft_token() {
    let mut app = file_app();
    feed(&mut app, b"see @RUxyz tail");
    assert!(app.file_scan().is_none());
    for _ in 0..8 {
        feed(&mut app, b"\x1b[D");
    }
    assert_eq!(app.ui.composer.caret(), 7);
    assert_eq!(app.session.complete.len(), 1);
    let (id, cwd, _) = app.file_scan().unwrap();
    assert_eq!(cwd, Path::new("workspace"));
    assert!(app.session.complete.is_loading());
    app.files_loaded(
        id,
        [
            "src/Run.rs",
            "run/tool.rs",
            "a/prerun.txt",
            "r/u/n.rs",
            "src/lib.rs",
        ]
        .map(str::to_owned)
        .into(),
    );
    assert_eq!(app.session.complete.len(), 4);
    feed(&mut app, b"\x1b[B");
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "see run/tool.rs tail");
    assert_eq!(app.ui.composer.caret(), "see run/tool.rs ".len());

    feed(&mut app, b"\x1f");
    assert_eq!(app.ui.composer.text(), "see @RUxyz tail");
    assert_eq!(app.ui.composer.caret(), 7);
}

#[test]
fn refreshed_exact_file_displaces_a_cached_default_but_requires_a_new_paint() {
    let mut app = file_app();
    let mut out = ShadowDiff::new(Vec::new());
    feed(&mut app, b"@");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["hand0000".into()]);
    feed(&mut app, b"han");
    let (id, ..) = app.file_scan().unwrap();
    paint(&mut app, &mut out);
    assert_eq!(app.session.complete.selected_file(), Some("hand0000"));
    app.files_loaded(id, vec!["hand0000".into(), "nested/han.rs".into()]);
    assert_eq!(app.session.complete.selected_file(), Some("nested/han.rs"));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "@han");
    paint(&mut app, &mut out);
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "nested/han.rs ");
}

#[test]
fn new_file_token_refreshes_the_snapshot_without_moving_selection() {
    let mut app = file_app();
    feed(&mut app, b"@file");
    let (old, ..) = app.file_scan().unwrap();
    app.files_loaded(old, vec!["file-a.txt".into(), "file-b.txt".into()]);
    feed(&mut app, b" \x1b[D");
    let (id, ..) = app.file_scan().unwrap();
    assert_ne!(id, old);
    assert!(!app.session.complete.is_loading());
    assert_eq!(app.session.complete.len(), 2);
    feed(&mut app, b"\x1b[B");
    assert_eq!(app.session.complete.selected_file(), Some("file-b.txt"));
    app.files_loaded(
        id,
        vec!["file-a.txt".into(), "file-b.txt".into(), "file.txt".into()],
    );
    assert_eq!(app.session.complete.len(), 3);
    assert_eq!(app.session.complete.selected_file(), Some("file-b.txt"));
    feed(&mut app, b".txt");
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "file.txt ");
}

struct Output<'a>(&'a Cell<bool>);
impl io::Write for Output<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.0.get() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn fuzzy_slash_enter_only_edits_the_draft() {
    for (query, name) in [
        ("/sel", "/selected-models"),
        ("/sm", "/selected-models"),
        ("/ch", "/changes"),
        ("/chg", "/changes"),
        ("/qt", "/quit"),
    ] {
        let mut app = TuiApp::new(80, 24);
        feed(&mut app, query.as_bytes());
        let mut out = ShadowDiff::new(Vec::new());
        paint(&mut app, &mut out);
        feed(&mut app, b"\r");
        assert_eq!(app.ui.composer.text(), name);
        assert!(app.session.menu.is_none());
        assert_eq!(app.next_action(), None);
    }
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"//qt\r");
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "/qt".into()
        })
    );
}

#[test]
fn unseen_slash_prefixes_complete_but_only_exact_commands_run() {
    for (prefix, full) in [
        ("/q", "/quit"),
        ("/co", "/compact"),
        ("/clear-h", "/clear-history"),
    ] {
        let mut app = TuiApp::new(80, 24);
        let blocked = Cell::new(true);
        let mut out = ShadowDiff::new(Output(&blocked));
        paint(&mut app, &mut out);
        feed(&mut app, format!("{prefix}\r").as_bytes());
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text().trim(), full);
    }
    let mut app = TuiApp::new(80, 24);
    feed(&mut app, b"/quit\r");
    assert_eq!(app.next_action(), Some(Action::Exit));
}

#[test]
fn settings_require_the_current_row_to_reach_the_writer() {
    for key in [Key::Enter, Key::Left, Key::Right, Key::Char(' ')] {
        let mut app = TuiApp::new(80, 24);
        app.ui.tool_display.grouped = key != Key::Right;
        let before = app.ui.tool_display.grouped;
        let blocked = Cell::new(false);
        let mut out = ShadowDiff::new(Output(&blocked));
        feed(&mut app, b"/settings\r");
        paint(&mut app, &mut out);
        for _ in 0..5 {
            app.step(TermEvent::Key(Key::Down), None).unwrap();
        }
        blocked.set(true);
        paint(&mut app, &mut out);
        assert!(out.has_pending_output());
        app.step(TermEvent::Key(key), None).unwrap();
        assert_eq!(app.ui.tool_display.grouped, before);
        assert_eq!(app.next_action(), None);
        blocked.set(false);
        paint(&mut app, &mut out);
        app.step(TermEvent::Key(key), None).unwrap();
        assert_eq!(app.ui.tool_display.grouped, !before);
        assert!(matches!(app.next_action(), Some(Action::SaveUiPrefs(_))));
    }
}

#[test]
fn blocked_stream_allows_typing_picker_cancellation_and_stop() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        for cancel in [Key::Escape, Key::Ctrl('c')] {
            let mut app = TuiApp::new(80, 24);
            app.set_mode(mode);
            let turn = TurnId(1);
            app.activate(turn);
            app.ui.composer.remember("old prompt".into()).unwrap();
            let blocked = Cell::new(false);
            let mut out = ShadowDiff::new(Output(&blocked));
            let now = Instant::now();
            app.pump(&mut Default::default(), now, &mut out).unwrap();
            blocked.set(true);
            let mut tick = |app: &mut TuiApp, events: &mut _, i| {
                app.live(
                    turn,
                    ion_session::Seq(0),
                    ion_session::LiveTail {
                        text: "progress ".repeat(i),
                        ..Default::default()
                    },
                );
                app.pump(
                    events,
                    now + std::time::Duration::from_millis(20 * i as u64),
                    &mut out,
                )
                .unwrap();
            };
            let mut events = Decoder::default().feed(b"draft").into();
            tick(&mut app, &mut events, 1);
            assert_eq!(app.ui.composer.text(), "draft");
            events.extend(Decoder::default().feed(b"\x12\r"));
            tick(&mut app, &mut events, 2);
            assert!(app.session.menu.is_some());
            events.push_back(TermEvent::Key(cancel));
            tick(&mut app, &mut events, 3);
            assert!(events.is_empty(), "{mode:?} {cancel:?}: {events:?}");
            assert!(app.session.menu.is_none());
            assert_eq!(app.ui.composer.text(), "draft");
            assert_eq!(app.next_action(), None);
            events.push_back(TermEvent::Key(Key::Escape));
            tick(&mut app, &mut events, 4);
            assert_eq!(app.next_action(), Some(Action::Interrupt));
            assert_eq!(app.session.active, Some(turn));
            blocked.set(false);
            tick(&mut app, &mut events, 5);
            assert_eq!(app.next_action(), None);
            assert_eq!(app.ui.composer.text(), "draft");
        }
    }
}

#[test]
fn visible_recall_is_not_held_by_a_blocked_stream_repaint() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.ui.composer.remember("old prompt".into()).unwrap();
    let blocked = Cell::new(false);
    let mut out = ShadowDiff::new(Output(&blocked));
    let now = Instant::now();
    let mut events = Decoder::default().feed(b"\x12").into();
    app.pump(&mut events, now, &mut out).unwrap();
    assert!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .painted_selection()
            .is_some()
    );
    blocked.set(true);
    app.live(
        turn,
        ion_session::Seq(0),
        ion_session::LiveTail {
            text: "stream in progress".into(),
            ..Default::default()
        },
    );
    // There is only one row, so Down does not change the visible choice.
    events.extend(Decoder::default().feed(b"\x1b[B\r"));
    app.pump(&mut events, now, &mut out).unwrap();
    assert!(out.has_pending_output());
    app.pump(&mut events, now, &mut out).unwrap();
    assert_eq!(app.ui.composer.text(), "old prompt");
    assert!(events.is_empty());
    assert_eq!(app.next_action(), None);
}

#[test]
fn separate_enter_waits_for_filtered_prompt_paint_without_sending() {
    for replace in [false, true] {
        let mut app = TuiApp::new(80, 24);
        let blocked = Cell::new(false);
        let mut out = ShadowDiff::new(Output(&blocked));
        let now = Instant::now();
        app.ui.composer.remember("check parser".into()).unwrap();
        app.ui.composer.remember("other".into()).unwrap();
        app.ui.composer.insert("parked");
        let mut events = Decoder::default().feed(b"\x12").into();
        app.pump(&mut events, now, &mut out).unwrap();
        blocked.set(true);
        events.extend(Decoder::default().feed(b"parser"));
        app.pump(&mut events, now, &mut out).unwrap();
        assert!(out.writing_frame());
        events.push_back(TermEvent::Key(Key::Enter));
        app.pump(&mut events, now, &mut out).unwrap();
        assert_eq!(app.ui.composer.text(), "parked");
        assert_eq!(events.len(), 1);
        if replace {
            app.search_prompts();
        }
        blocked.set(false);
        for _ in 0..3 {
            app.pump(&mut events, now, &mut out).unwrap();
        }
        assert!(events.is_empty());
        assert_eq!(
            app.ui.composer.text(),
            if replace { "parked" } else { "check parser" }
        );
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn recall_waits_through_blocked_screen_switch_and_paint() {
    for separate in [false, true] {
        let mut app = TuiApp::new(80, 24);
        let blocked = Cell::new(false);
        let mut out = ShadowDiff::new(Output(&blocked));
        let now = Instant::now();
        app.ui.composer.remember("remembered".into()).unwrap();
        app.ui.composer.insert("parked");
        app.pump(&mut Default::default(), now, &mut out).unwrap();
        let mut events = Decoder::default().feed(b"\x12").into();
        blocked.set(true);
        if separate {
            app.pump(&mut events, now, &mut out).unwrap();
            assert!(out.has_pending_output() && !out.writing_frame());
        }
        events.push_back(TermEvent::Key(Key::Enter));
        for _ in 0..3 {
            app.pump(&mut events, now, &mut out).unwrap();
            assert_eq!(app.ui.composer.text(), "parked");
            assert_eq!(events.len(), 1);
        }
        blocked.set(false);
        for _ in 0..3 {
            app.pump(&mut events, now, &mut out).unwrap();
        }
        assert!(events.is_empty());
        assert_eq!(app.ui.composer.text(), "remembered");
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn blocked_file_navigation_waits_for_paint_but_not_for_a_replacement() {
    for replace in [false, true] {
        let mut app = file_app();
        let blocked = Cell::new(false);
        let mut out = ShadowDiff::new(Output(&blocked));
        feed(&mut app, b"@file");
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["file-a".into(), "file-b".into()]);
        feed(&mut app, b" \x1b[D");
        let (id, ..) = app.file_scan().unwrap();
        paint(&mut app, &mut out);
        let mut events = Decoder::default().feed(b"\x1b[B\t").into();
        let now = Instant::now();
        blocked.set(true);
        app.pump(&mut events, now, &mut out).unwrap();
        assert_eq!(app.session.complete.selected_file(), Some("file-b"));
        if replace {
            app.files_loaded(id, vec!["file-other".into()]);
        }
        app.pump(&mut events, now, &mut out).unwrap();
        assert_eq!(events.is_empty(), replace);
        assert_eq!(app.ui.composer.text(), "@file ");
        blocked.set(false);
        for _ in 0..3 {
            app.pump(&mut events, now, &mut out).unwrap();
        }
        assert_eq!(
            app.ui.composer.text(),
            if replace { "@file " } else { "file-b " }
        );
        assert!(events.is_empty());
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn empty_paste_keeps_enter_bound_to_the_painted_file() {
    let mut app = file_app();
    let mut out = ShadowDiff::new(Vec::new());
    feed(&mut app, b"inspect @fix");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["fixture.rs".into()]);
    paint(&mut app, &mut out);
    let mut events = Decoder::default().feed(b"\x1b[200~\x1b[201~\r").into();
    for _ in 0..2 {
        app.pump(&mut events, Instant::now(), &mut out).unwrap();
    }
    assert!(events.is_empty());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.ui.composer.text(), "inspect fixture.rs ");
}

#[test]
fn repeated_confirmation_only_inserts_the_selected_path() {
    for enter in [b"\r".as_slice(), b"\x1b[13;3u"] {
        // Legacy terminals can deliver the repeat in this read or the next.
        for presses in [1, 2] {
            let mut app = file_app();
            let mut out = ShadowDiff::new(Vec::new());
            feed(&mut app, b"inspect @fix");
            let (id, ..) = app.file_scan().unwrap();
            app.files_loaded(id, vec!["fixture.rs".into()]);
            paint(&mut app, &mut out);
            feed(&mut app, &enter.repeat(presses));
            paint(&mut app, &mut out);
            feed(&mut app, enter);
            assert_eq!(app.next_action(), None);
            assert_eq!(app.ui.composer.text(), "inspect fixture.rs ");
            feed(&mut app, b"please\r");
            assert!(
                matches!(app.next_action(), Some(Action::Submit { text, .. }) if text == "inspect fixture.rs please")
            );
        }
    }
}

#[test]
fn queued_file_enter_cannot_submit_the_draft_when_results_disappear() {
    for resize in [false, true] {
        let mut app = file_app();
        let blocked = Cell::new(false);
        let mut out = ShadowDiff::new(Output(&blocked));
        feed(&mut app, b"@file");
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["file-a".into(), "file-b".into()]);
        feed(&mut app, b" \x1b[D");
        let (id, ..) = app.file_scan().unwrap();
        paint(&mut app, &mut out);
        let mut events = Decoder::default().feed(b"\x1b[B\r\r").into();
        let now = Instant::now();
        blocked.set(true);
        app.pump(&mut events, now, &mut out).unwrap();
        app.files_loaded(id, Vec::new());
        if resize {
            events.push_front(TermEvent::Resize(80, 25));
        }
        app.pump(&mut events, now, &mut out).unwrap();
        assert_eq!(app.next_action(), None);
        assert!(events.is_empty());
        assert_eq!(app.ui.composer.text(), "@file ");
    }
}

#[test]
fn refresh_does_not_confirm_an_unseen_replacement() {
    let mut app = file_app();
    let blocked = Cell::new(false);
    let mut out = ShadowDiff::new(Output(&blocked));
    feed(&mut app, b"@file");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["file-old.txt".into()]);
    feed(&mut app, b" \x1b[D");
    let (id, ..) = app.file_scan().unwrap();
    paint(&mut app, &mut out);
    assert!(row(out.shadow().unwrap(), 22).starts_with(" › file-old.txt"));

    app.files_loaded(id, vec!["file-new.txt".into()]);
    feed(&mut app, b"\r\t");
    assert_eq!(app.ui.composer.text(), "@file ");
    assert_eq!(app.next_action(), None);
    blocked.set(true);
    paint(&mut app, &mut out);
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "@file ");
    blocked.set(false);
    paint(&mut app, &mut out);
    feed(&mut app, b"\r");
    assert_eq!(app.ui.composer.text(), "file-new.txt ");
}

#[test]
fn file_completion_in_wrappers() {
    for prefix in ["(", "[", "{", "<", "`", "'", "\"", "see (["] {
        let mut app = file_app();
        feed(&mut app, format!("{prefix}@fo").as_bytes());
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["foo.rs".into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        assert_eq!(app.ui.composer.text(), format!("{prefix}foo.rs "));
    }
    let mut app = file_app();
    feed(&mut app, b"email@foo");
    assert!(app.file_scan().is_none());
}

#[test]
fn adjacent_file_references_complete_independently() {
    for sep in [",", ";", "):("] {
        for first in [false, true] {
            let mut app = file_app();
            feed(&mut app, format!("@one{sep}@two").as_bytes());
            if first {
                feed(&mut app, b"\x01\x1b[C\x1b[C\x1b[C\x1b[C");
            }
            let (id, _, query) = app.file_scan().unwrap();
            assert_eq!(query, if first { "one" } else { "two" });
            app.files_loaded(id, vec!["one.rs".into(), "two.rs".into()]);
            paint(&mut app, &mut ShadowDiff::new(Vec::new()));
            feed(&mut app, b"\t");
            let expected = if first {
                format!("one.rs{sep}@two")
            } else {
                format!("@one{sep}two.rs ")
            };
            assert_eq!(app.ui.composer.text(), expected);
        }
    }
}

#[test]
fn file_completion_keeps_a_location_after_the_caret() {
    for suffix in [":42", ":42:7", ":42:7)"] {
        let mut app = file_app();
        feed(
            &mut app,
            format!("@src/fi{suffix}{}", "\x1b[D".repeat(suffix.len())).as_bytes(),
        );
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["src/file.rs".into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        assert_eq!(app.ui.composer.text(), format!("src/file.rs{suffix}"));
    }
}

#[test]
fn file_completion_preserves_trailing_punctuation() {
    for suffix in [")", "]", "}", ">", "`", ",", ";", ":", "'", "\""] {
        let mut app = file_app();
        feed(
            &mut app,
            format!("(see @src/fix{suffix}\x1b[D\x1b[D").as_bytes(),
        );
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec!["src/file.rs".into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        let text = format!("(see src/file.rs{suffix}");
        assert_eq!(app.ui.composer.text(), text);
        feed(&mut app, b"\r");
        assert_eq!(
            app.next_action(),
            Some(Action::Submit {
                intent: Intent::Start,
                text
            })
        );
    }
}

#[test]
fn quoted_file_completion_round_trips_spaces_and_quotes() {
    for path in [
        "my file.txt",
        "my \\\"file\".txt",
        "my(file),a;b:c[d]{e}.txt",
    ] {
        let token = format!("{path:?}");
        let mut app = file_app();
        let mut out = ShadowDiff::new(Vec::new());
        feed(&mut app, b"see @\"my");
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec![path.into()]);
        paint(&mut app, &mut out);
        feed(&mut app, b"\tmore");
        let text = format!("see {token} more");
        assert_eq!(app.ui.composer.text(), text);

        feed(&mut app, b"\x1f");
        assert_eq!(app.ui.composer.text(), format!("see {token} "));
        feed(&mut app, b"\x1f");
        assert_eq!(app.ui.composer.text(), "see @\"my");
    }
}

#[test]
fn closing_quote_is_part_of_the_token_but_not_the_query() {
    let mut app = file_app();
    feed(&mut app, b"@\"my file\"");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["my file.txt".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "\"my file.txt\" ");
}

#[test]
fn delayed_files_do_not_reopen_dismissed_or_stale_tokens() {
    for event in [
        TermEvent::Key(Key::Escape),
        TermEvent::Paste("un".into()),
        TermEvent::Key(Key::Char(' ')),
    ] {
        let mut app = file_app();
        feed(&mut app, b"@r");
        let (old, ..) = app.file_scan().unwrap();
        app.step(event, None).unwrap();
        assert_eq!(app.next_action(), None);
        assert!(app.file_scan().is_none());

        app.files_loaded(old, vec!["Run.rs".into()]);
        assert_eq!(app.session.complete.len(), 0);
        app.step(TermEvent::Resize(80, 25), None).unwrap();
        assert_eq!(app.session.complete.len(), 0);
        feed(&mut app, b" @ru");
        let (id, ..) = app.file_scan().unwrap();
        assert_ne!(id, old);
        app.files_loaded(old, vec!["Run.rs".into()]);
        assert_eq!(app.session.complete.len(), 1);
        app.files_loaded(id, vec!["Rust.rs".into()]);
        assert_eq!(app.session.complete.selected_file(), Some("Rust.rs"));
    }
}

#[test]
fn cwd_change_rejects_old_results_and_invalidates_the_cache() {
    let mut app = file_app();
    feed(&mut app, b"@r");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["Run.rs".into()]);
    feed(&mut app, b" @r");
    let (old, ..) = app.file_scan().unwrap();
    assert_eq!(app.session.complete.len(), 1);

    app.session.snapshot.settings.as_mut().unwrap().cwd = "other".into();
    app.files_loaded(old, vec!["Rejected.rs".into()]);
    app.update_complete();
    assert!(app.session.complete.is_loading());
    assert_eq!(app.session.complete.len(), 1);
    let (id, cwd, _) = app.file_scan().unwrap();
    assert_eq!(cwd, Path::new("other"));
    app.files_loaded(old, vec!["Rejected.rs".into()]);
    app.files_loaded(id, vec!["Right.rs".into()]);
    assert_eq!(app.session.complete.selected_file(), Some("Right.rs"));
}

#[test]
fn only_a_visible_scan_owns_the_first_escape() {
    for cached in [false, true] {
        let mut app = file_app();
        feed(&mut app, b"@r");
        if cached {
            let (id, ..) = app.file_scan().unwrap();
            app.files_loaded(id, vec!["Run.rs".into()]);
            feed(&mut app, b" @r");
            app.step(TermEvent::Resize(80, 4), None).unwrap();
            assert_eq!(app.dock_layout().popup_len(), 0);
            app.set_compacting(true);
        } else {
            app.admitted(TurnId(1));
        }
        let (id, ..) = app.file_scan().unwrap();
        feed(&mut app, b"\x1b");
        if !cached {
            assert_eq!(app.next_action(), None);
            feed(&mut app, b"\x1b");
        }
        assert_eq!(app.next_action(), Some(Action::Interrupt));
        assert!(app.file_scan().is_none());
        app.files_loaded(id, vec!["Run.rs".into()]);
        assert_eq!(app.session.complete.len(), 0);
    }
}

#[test]
fn file_completion_never_consumes_the_leading_space_of_a_fold() {
    let mut app = file_app();
    let paste = " text".repeat(250);
    app.step(TermEvent::Paste(paste.clone()), None).unwrap();
    app.step(TermEvent::Key(Key::Left), None).unwrap();
    feed(&mut app, b"@sr");
    let (id, _, _) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["src/lib.rs".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    let path = "src/lib.rs";
    assert_eq!(app.ui.composer.text(), format!("{path}{paste}"));
    assert_eq!(app.ui.composer.caret(), path.len());
    assert!(app.ui.composer.is_folded(path.len()..path.len() + 1));
}

#[test]
fn folded_quotes_cannot_capture_a_visible_file_reference() {
    let mut app = file_app();
    let paste = format!("@\"{}", "界".repeat(1100));
    app.step(TermEvent::Paste(paste.clone()), None).unwrap();
    feed(&mut app, b" @sr");
    let (id, _, query) = app.file_scan().expect("visible reference");
    assert_eq!(query, "sr");
    app.files_loaded(id, vec!["src/lib.rs".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), format!("{paste} src/lib.rs "));
}

#[test]
fn pasted_at_reference_submits_on_enter_without_autocomplete_hijack() {
    let mut app = file_app();
    app.step(TermEvent::Paste("inspect @src/Run.rs".into()), None)
        .unwrap();
    assert!(app.file_scan().is_none());
    app.step(TermEvent::Key(Key::Enter), None).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::Start,
            text: "inspect @src/Run.rs".into(),
        })
    );
}

#[test]
fn directory_completion_keeps_the_at_token_open_for_slash_descent() {
    let mut app = file_app();
    feed(&mut app, b"@sr");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["src/".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "@src/");
    let (id, cwd, _) = app.file_scan().unwrap();
    assert_eq!(cwd, Path::new("workspace"));
    assert_eq!(app.file_scan().unwrap().2, "src/");
    assert!(app.session.complete.is_loading());

    app.files_loaded(id, vec!["src/main.rs".into()]);
    assert_eq!(app.session.complete.len(), 1);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "src/main.rs ");
    assert!(app.file_scan().is_none());
}

#[test]
fn directory_completion_handles_spaces_quotes_and_workspace_prefixes() {
    for (draft, directory, accepted) in [
        ("@my", "my dir/", "@\"my dir/"),
        ("@\"my", "my dir/", "@\"my dir/"),
        ("@sp", "sp\"ace/", "@\"sp\\\"ace/"),
        ("@./sr", "src/nested/", "@./src/nested/"),
        ("@ty", "@types/", "@./@types/"),
        ("@~/", "~/notes/", "@./~/notes/"),
    ] {
        let mut app = file_app();
        feed(&mut app, draft.as_bytes());
        let (id, ..) = app.file_scan().unwrap();
        app.files_loaded(id, vec![directory.into()]);
        paint(&mut app, &mut ShadowDiff::new(Vec::new()));
        feed(&mut app, b"\t");
        assert_eq!(app.ui.composer.text(), accepted, "{draft}");
        assert!(app.file_scan().is_some(), "{draft}");
    }

    let mut app = file_app();
    feed(&mut app, b"see @my");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["my dir/".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "see @\"my dir/");
    let (id, ..) = app.file_scan().unwrap();
    assert_eq!(app.file_scan().unwrap().2, "my dir/");
    app.files_loaded(id, vec!["my dir/file name.txt".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "see \"my dir/file name.txt\" ");
}

#[test]
fn scoped_rescan_keeps_a_visible_identical_file_confirmable() {
    let mut app = file_app();
    let mut out = ShadowDiff::new(Vec::new());
    feed(&mut app, b"@my do not edit\x01\x1b[C\x1b[C\x1b[C");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["my dir/".into(), "my dir/file.txt".into()]);
    paint(&mut app, &mut out);
    feed(&mut app, b"\t");
    let (id, ..) = app.file_scan().unwrap();
    paint(&mut app, &mut out);
    assert!(app.session.complete.file_visible());
    app.files_loaded(id, vec!["my dir/file.txt".into()]);
    // Tab may arrive before another frame after the narrower scan.
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "\"my dir/file.txt\" do not edit");
}

#[test]
fn quoted_directory_descent_preserves_the_rest_of_the_draft() {
    for tail in [" and notes", ") then \"review\"", ", @other", " — 日本語"] {
        let mut app = file_app();
        feed(&mut app, format!("see @my{tail}").as_bytes());
        for _ in tail.chars() {
            feed(&mut app, b"\x1b[D");
        }
        for path in ["my dir/", "my dir/sub/", "my dir/sub/file.txt"] {
            let (id, ..) = app.file_scan().unwrap();
            app.files_loaded(id, vec![path.into()]);
            paint(&mut app, &mut ShadowDiff::new(Vec::new()));
            feed(&mut app, b"\t");
        }
        assert_eq!(
            app.ui.composer.text(),
            format!("see \"my dir/sub/file.txt\"{tail}")
        );
        feed(&mut app, b"\x1f\x1f\x1f");
        assert_eq!(app.ui.composer.text(), format!("see @my{tail}"));
    }
}

#[test]
fn directory_completion_preserves_wrappers_and_trailing_punctuation() {
    let mut app = file_app();
    feed(&mut app, b"(see @sr)\x1b[D");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["src/".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "(see @src/)");
    assert_eq!(app.file_scan().unwrap().2, "src/");
    assert!(app.file_scan().is_some());
}

#[test]
fn tab_prefers_a_shallow_filename_to_a_shorter_nested_prefix() {
    let mut app = file_app();
    feed(&mut app, b"@han");
    let (id, ..) = app.file_scan().unwrap();
    app.files_loaded(id, vec!["a/b/c/d/e/handle.rs".into(), "handoff.md".into()]);
    paint(&mut app, &mut ShadowDiff::new(Vec::new()));
    feed(&mut app, b"\t");
    assert_eq!(app.ui.composer.text(), "handoff.md ");
    assert!(file_score("a/b/han.rs", "han") < file_score("handle.rs", "han"));
    assert!(file_score("a/b/handoff.md", "hdf") < file_score("h/d/f.rs", "hdf"));
}
