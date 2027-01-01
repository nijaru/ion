#![allow(clippy::unwrap_used)]

use std::time::Instant;

use ion_session::TurnId;

use super::*;
use crate::view::style::SELECT;
use crate::{Key, Mode, Paint, ShadowDiff, TermEvent};

fn row(frame: &Frame, y: u16) -> String {
    let w = usize::from(frame.size().0);
    frame.cells()[usize::from(y) * w..(usize::from(y) + 1) * w]
        .iter()
        .map(|c| c.ch)
        .collect()
}

#[test]
fn changes_keeps_adjacent_commands_and_revision_on_a_second_phone_hint() {
    let mut app = TuiApp::new(48, 20);
    let id = |n| ion_session::ItemId {
        seq: ion_session::Seq(n),
        sub: 0,
    };
    app.open_menu(
        MenuScreen::Changes,
        vec![crate::PickerRow {
            id: Choice::PublishedChange {
                id: id(2),
                before: Some(id(1)),
                after: Some(id(3)),
                context: "Bash before: #1 failed · after: #3 ok".into(),
            },
            label: "file.rs".into(),
            available: true,
        }],
        None,
    );
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert_eq!(layout.footer.len(), 2);
    assert!(row(&frame, layout.footer.start).contains("Enter inspect"));
    assert!(row(&frame, layout.footer.start + 1).contains("← before  → after  Ctrl+R revise"));
}

#[test]
fn highlighted_model_ids_use_available_width_or_wrap_in_full() {
    for (w, n) in [(22, 18), (48, 28), (100, 28), (100, 55)] {
        let mut app = TuiApp::new(w, 20);
        let ids = ["red", "blue"].map(|v| format!("lab/{}-{v}-{}", "a".repeat(n), "b".repeat(n)));
        let rows = ids
            .iter()
            .map(|id| crate::PickerRow {
                id: Choice::Model(id.clone()),
                label: id.clone(),
                available: true,
            })
            .collect();
        app.open_menu(MenuScreen::Models(Default::default()), rows, None);
        for id in &ids {
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let Body::Picker {
                list, description, ..
            } = layout.dock.unwrap().body
            else {
                panic!()
            };
            let selected = list
                .map(|y| row(&frame, y))
                .find(|s| s.contains('›'))
                .unwrap();
            if w == 100 && n == 28 {
                assert!(selected.contains(&id[4..]), "{selected}");
            } else {
                assert!(selected.contains('…'), "{selected}");
                let detail: String = description
                    .map(|y| row(&frame, y).trim().to_owned())
                    .collect();
                assert_eq!(&detail, id);
                app.session.menu.as_mut().unwrap().warning = Some("Refresh failed".into());
                let layout = app.dock_layout();
                let frame = app.frame(&layout);
                let Body::Picker {
                    mut description, ..
                } = layout.dock.unwrap().body
                else {
                    panic!()
                };
                assert_eq!(
                    row(&frame, description.next_back().unwrap()).trim(),
                    "Refresh failed"
                );
                let shown: String = description
                    .map(|y| row(&frame, y).trim().to_owned())
                    .collect();
                assert_eq!(&shown, id);
                app.session.menu.as_mut().unwrap().warning = None;
            }
            app.key(Key::Down);
        }
    }
}

#[test]
fn compact_pickers_keep_the_escape_hint_and_both_ends_of_long_routes() {
    let mut help = TuiApp::new(38, 12);
    help.ui.composer.insert("/help");
    help.submit_command(false);
    let layout = help.dock_layout();
    let frame = help.frame(&layout);
    assert!((0..12).any(|y| row(&frame, y).contains("Expand/collapse tools")));
    for w in [16, 24, 38] {
        let mut app = TuiApp::new(w, 8);
        for kind in [
            MenuScreen::Sessions(Default::default()),
            MenuScreen::Help,
            MenuScreen::SessionInfo,
            MenuScreen::Models(Default::default()),
        ] {
            let label = "local/vendor/very-long-model-id-instruct";
            let id = Choice::Model(label.into());
            app.open_menu(
                kind,
                vec![crate::PickerRow {
                    id: id.clone(),
                    label: label.into(),
                    available: true,
                }],
                Some(id),
            );
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            assert!(
                layout
                    .footer
                    .clone()
                    .any(|y| row(&frame, y).contains("Esc"))
            );
            if matches!(
                app.session.menu.as_ref().unwrap().screen,
                MenuScreen::Models(_)
            ) {
                assert!((0..8).any(|y| {
                    let line = row(&frame, y);
                    line.contains("› ✓")
                        && line.contains("…")
                        && line.contains("ct")
                        && line.contains("lo")
                }));
            }
        }
    }
}

#[test]
fn picker_hints_tighten_before_losing_actions() {
    let mut app = TuiApp::new(50, 24);
    app.ui.editable_tools.push(crate::ToolSetting::CodeExec);
    app.ui.composer.insert("/settings");
    app.submit_command(false);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let title = (0..24)
        .find(|&y| row(&frame, y).contains("Settings ("))
        .unwrap();
    assert_eq!(frame.cells()[usize::from(title) * 50 + 4].style, BOLD);
    assert_eq!(layout.footer.len(), 1);
    assert_eq!(
        row(&frame, 23).trim(),
        "↑↓ move  ← off  → on  Enter toggle  Esc close"
    );
}

#[test]
fn prompt_hints_follow_the_filtered_history_and_navigation_bounds() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.remember("older".into()).unwrap();
    app.ui.composer.remember("recent".into()).unwrap();
    app.key(Key::Ctrl('r'));
    let hints = |app: &mut TuiApp| {
        let layout = app.dock_layout();
        row(&app.frame(&layout), 23)
    };
    assert!(hints(&mut app).contains("Ctrl+R older"));
    app.key(Key::Ctrl('r'));
    assert!(hints(&mut app).contains("↑ newer"));
    app.key(Key::Char('x'));
    let empty = hints(&mut app);
    assert!(
        empty.contains("Esc clear") && empty.contains("Ctrl+C close") && !empty.contains("Enter"),
        "{empty}"
    );
    app.key(Key::Ctrl('u'));
    app.key(Key::Char('c'));
    let single = hints(&mut app);
    assert!(
        single.contains("Enter recall")
            && single.contains("Esc clear")
            && !single.contains("older"),
        "{single}"
    );
}

#[test]
fn interactive_lists_share_a_compact_page_without_padding_short_catalogs() {
    for n in [3, 50] {
        for kind in [
            MenuScreen::Sessions(Default::default()),
            MenuScreen::Providers,
            MenuScreen::Prompts,
            MenuScreen::Fork,
            MenuScreen::Tree { loading: true },
            MenuScreen::Settings,
            MenuScreen::Commands,
            MenuScreen::Changes,
            MenuScreen::Login,
            MenuScreen::Logout,
            MenuScreen::Help,
            MenuScreen::SessionInfo,
        ] {
            let mut app = TuiApp::new(100, 40);
            let rows = (0..n)
                .map(|i| crate::PickerRow {
                    id: Choice::Shortcut(i),
                    label: i.to_string(),
                    available: true,
                })
                .collect();
            app.open_menu(kind, rows, None);
            let dock = app.dock_layout().dock.unwrap();
            let menu = app.session.menu.as_ref().unwrap();
            if matches!(menu.screen, MenuScreen::Help | MenuScreen::SessionInfo) {
                assert!(dock.choices() >= n.min(20), "{}", menu.title());
            } else {
                assert_eq!(dock.choices(), n.min(12), "{}", menu.title());
            }
        }
    }
}

#[tokio::test]
async fn model_pickers_fit_small_catalogs_and_page_large_ones() {
    struct Host(usize);
    impl crate::TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let rows = (0..self.0)
                .map(|i| {
                    let id = format!("lab-{i:02}/choice-{i:02}");
                    crate::PickerRow {
                        label: id.clone(),
                        id,
                        available: true,
                    }
                })
                .collect::<Vec<_>>();
            Ok(rows.into())
        }
    }
    for (width, height, count) in [(100, 40, 3), (80, 40, 33), (120, 50, 80)] {
        for key in [None, Some(Key::Ctrl('e')), Some(Key::Tab)] {
            let mut app = TuiApp::new(width, height);
            let host = Host(count);
            app.start_models("");
            app.load_models(app.models_request().unwrap(), &host, Some(Ok(())))
                .await;
            if let Some(key) = key {
                app.key(key);
                if key == Key::Ctrl('e') {
                    assert_eq!(app.next_action(), Some(crate::Action::ScopedModels));
                    app.scoped_models(&host).await.unwrap();
                }
            }
            let count = count + usize::from(key == Some(Key::Tab));
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let Body::Picker { list, .. } = layout.dock.unwrap().body else {
                panic!()
            };
            assert_eq!(list.len(), count.min(12));
            assert!(list.clone().all(|y| !row(&frame, y).trim().is_empty()));
            if key == Some(Key::Ctrl('e')) {
                assert_eq!(layout.footer.len(), 1);
                assert!(row(&frame, layout.footer.start).contains("Alt+↑↓ reorder"));
            }
            app.key(Key::PageDown);
            assert_eq!(
                app.session.menu.as_ref().unwrap().picker.position(),
                Some((count.min(13), count))
            );
        }
    }
}

#[tokio::test]
async fn model_reorder_hint_requires_another_visible_favorite() {
    struct Host;
    impl crate::TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let rows =
                ["lab/one", "lab/two", "lab/three", "peer/four"].map(|id| crate::PickerRow {
                    id: id.into(),
                    label: id.into(),
                    available: true,
                });
            Ok(crate::ModelCatalog {
                rows: rows.to_vec(),
                saved: vec!["lab/one".into(), "lab/two".into()],
                ..Default::default()
            })
        }
    }
    for (width, query, active, show) in [
        (100, "", "lab/one", true),
        (100, "", "lab/two", true),
        (100, "", "lab/three", false),
        (100, "one", "lab/one", false),
        (80, "", "lab/one", true),
        (40, "", "lab/one", false),
    ] {
        let mut app = TuiApp::new(width, 18);
        app.start_models(query);
        app.session.menu.as_mut().unwrap().active = Some(Choice::Model(active.into()));
        let token = app.models_request().unwrap();
        app.load_models(token, &Host, Some(Ok(()))).await;
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        assert_eq!(layout.footer.len(), 1);
        let hints = row(&frame, layout.footer.start);
        assert_eq!(hints.contains("Alt+↑↓ reorder"), show, "{hints}");
        assert_eq!(
            hints.contains("Ctrl+S pin default"),
            width == 100,
            "{hints}"
        );
        assert!(
            !hints.contains("Ctrl+E") && !hints.contains("Ctrl+L"),
            "{hints}"
        );
        if width == 100 && active == "lab/one" && query.is_empty() {
            assert_eq!(
                hints.split_whitespace().collect::<Vec<_>>().join(" "),
                "Enter select Tab provider Ctrl+F unfavorite Alt+↑↓ reorder Ctrl+S pin default Esc close"
            );
            app.key(Key::Tab);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            assert_eq!(layout.footer.len(), 1);
            assert_eq!(
                row(&frame, layout.footer.start).trim(),
                "Enter filter    Esc back"
            );
        }
    }
}

#[test]
fn model_hints_offer_management_without_matches_and_filter_only_multiple_providers() {
    let mut app = TuiApp::new(40, 17);
    for ids in [&["lab/a", "lab/b"][..], &["lab/a", "peer/b"]] {
        let rows = ids
            .iter()
            .map(|&id| crate::PickerRow {
                id: Choice::Model(id.into()),
                label: id.into(),
                available: true,
            })
            .collect();
        app.open_menu(MenuScreen::Models(Default::default()), rows, None);
        app.session.menu.as_mut().unwrap().paste("missing");
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let hints = layout
            .footer
            .map(|y| row(&frame, y))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!hints.contains("Ctrl+P"), "{hints}");
        assert_eq!(
            hints.contains("Tab provider"),
            ids[1] == "peer/b",
            "{hints}"
        );
        assert!(
            hints.contains("Esc clear") && hints.contains("Ctrl+L providers"),
            "{hints}"
        );
        assert!(!hints.contains("Enter"), "{hints}");
    }
}

#[test]
fn phone_picker_shortcuts_wrap_without_cutting_off_actions() {
    let mut app = TuiApp::new(24, 40);
    for (kind, hints) in [
        (
            MenuScreen::Models(Default::default()),
            &["Enter select", "Esc"][..],
        ),
        (MenuScreen::Thinking, &["Enter select", "Esc close"][..]),
        (
            MenuScreen::Sessions(Default::default()),
            &[
                "Tab scope",
                "Ctrl+N named",
                "Ctrl+P path",
                "Enter resume",
                "Esc close",
            ],
        ),
        (MenuScreen::Settings, &["Enter toggle", "Esc"]),
    ] {
        let id = match kind {
            MenuScreen::Models(_) => Choice::Model("local/test".into()),
            MenuScreen::Sessions(_) => Choice::Session(crate::SessionTarget {
                path: "saved.db".into(),
                id: ion_session::SessionId("test".into()),
                rev: ion_session::Seq(1),
                digest: [0; 32],
                named: false,
                workspace: None,
            }),
            _ => Choice::Thinking(None),
        };
        let rows = vec![crate::PickerRow {
            id,
            label: "test".into(),
            available: true,
        }];
        if matches!(kind, MenuScreen::Settings) {
            app.ui.editable_tools.push(crate::ToolSetting::CodeExec);
            app.ui.composer.insert("/settings");
            app.submit_command(false);
        } else {
            app.open_menu(kind, rows, None);
        }
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let lines = layout
            .footer
            .clone()
            .map(|y| row(&frame, y))
            .collect::<Vec<_>>();
        for hint in hints {
            assert!(lines.iter().any(|l| l.contains(hint)), "{hint}: {lines:?}");
        }
        assert!(layout.live.end > 0);
    }
    app.open_menu(
        MenuScreen::Models(Default::default()),
        vec![crate::PickerRow {
            id: Choice::Model("local/test".into()),
            label: "local/test".into(),
            available: false,
        }],
        None,
    );
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let hint = layout
        .footer
        .map(|y| row(&frame, y).trim().to_owned())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(hint.contains("Unavailable") && hint.contains("Ctrl+L providers"));
    assert!(!hint.contains("Ctrl+E"));
    assert!(!hint.contains("Enter select"));

    let MenuScreen::Models(browser) = &mut app.session.menu.as_mut().unwrap().screen else {
        panic!()
    };
    browser
        .models
        .facts
        .entry("local/test".into())
        .or_default()
        .connection_conflict = true;
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let hint = layout.footer.map(|y| row(&frame, y)).collect::<String>();
    assert!(hint.contains("Conflict: ion use"), "{hint}");
    assert!(!hint.contains("/login"));
}

#[test]
fn short_pickers_cannot_confirm_hidden_input() {
    for (screen, id) in [
        (
            MenuScreen::ControlInput,
            Choice::SendLine(uuid::Uuid::nil()),
        ),
        (
            MenuScreen::Models(Default::default()),
            Choice::Model("lab/one".into()),
        ),
    ] {
        let mut app = TuiApp::new(80, 2);
        let mut out = ShadowDiff::new(Vec::new());
        app.open_menu(
            screen,
            vec![crate::PickerRow {
                id,
                label: "lab/one".into(),
                available: true,
            }],
            None,
        );
        app.key(Key::Char('a'));
        app.render(Instant::now(), &mut out).unwrap();
        assert!(out.shadow().unwrap().cursor().is_none());
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None);
        assert_eq!(app.session.menu.as_ref().unwrap().query, "a");
        app.step(TermEvent::Resize(80, 5), None).unwrap();
        app.key(Key::Enter);
        assert_eq!(app.next_action(), None);
        app.render(Instant::now(), &mut out).unwrap();
        assert!(out.shadow().unwrap().cursor().is_some());
        app.key(Key::Enter);
        assert!(app.next_action().is_some());
    }
}

#[test]
fn short_workspace_warning_keeps_the_filename_and_reason() {
    let mut app = TuiApp::new(80, 5);
    app.session.workspace_notice = Some(format!(
        "Workspace warning: /{}/AGENTS.md: permission denied",
        "long-directory/".repeat(12)
    ));
    app.ui.status = Some("Reloaded".into());
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let warning = row(&frame, layout.status_top);
    assert!(
        warning.contains("Workspace warning:") && warning.contains('…'),
        "{warning}"
    );
    assert!(
        warning.trim_end().ends_with("AGENTS.md: permission denied"),
        "{warning}"
    );
    assert!(row(&frame, layout.status_top + 1).contains("Reloaded"));
    assert!(frame.cursor().is_some());
}

#[test]
fn short_workspace_warning_preserves_instruction_filename_and_os_or_utf8_error() {
    for reason in [
        "Permission denied (os error 13)",
        "invalid utf-8 sequence of 1 bytes from index 0",
    ] {
        let mut app = TuiApp::new(80, 5);
        app.session.workspace_notice = Some(format!(
            "Workspace warning: instruction file /private/tmp/long-workspace-warning-{}/AGENTS.md: {reason}",
            "a".repeat(120)
        ));
        for status in [None, Some("Reloaded".into())] {
            app.ui.status = status;
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let rows: Vec<_> = (layout.status_top..5).map(|i| row(&frame, i)).collect();
            assert!(rows[0].contains("Workspace warning:"), "{rows:?}");
            let suffix = format!("…/AGENTS.md: {reason}");
            assert!(
                rows.iter().any(|r| r.trim_end().ends_with(&suffix)),
                "{rows:?}"
            );
            assert!(frame.cursor().is_some());
        }
    }
}

#[test]
fn one_row_handoff_counts_choices_without_selecting_the_first() {
    let mut app = TuiApp::new(80, 5);
    app.offer_handoff(
        crate::Destination {
            connection: None,
            id: "lab/one".into(),
            owner: Some("peer".into()),
            options: Default::default(),
        },
        "excerpt".into(),
        None,
    );
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 0).contains("lab/one (1/2)"));
    assert!(row(&frame, 1).contains("Continue with recent context"));
    assert!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .is_none()
    );
    app.key(Key::End);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 0).contains("lab/one (2/2)"));
    assert!(row(&frame, 1).contains("Start empty"));
    app.resize(80, 24);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(!(0..24).any(|y| row(&frame, y).contains("(2/2)")));
}

#[test]
fn short_docks_keep_the_failure_and_quit_confirmation_before_workspace_context() {
    for (mode, min) in [(Mode::Inline, 4), (Mode::Fullscreen, 3)] {
        let mut app = TuiApp::new(80, 5);
        app.set_mode(mode);
        app.session.workspace_notice = Some("Workspace warning: AGENTS.md".into());
        app.session.warning = Some("Save failed".into());
        app.ui.composer.insert("draft");
        app.key(Key::Ctrl('c'));
        for h in [min + 1, min, 8] {
            app.resize(80, h);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let screen = (0..h)
                .map(|y| row(&frame, y))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(frame.cursor().is_some());
            assert!(screen.contains("Save failed"), "{screen}");
            assert!(screen.contains("Press Ctrl+C again to quit"), "{screen}");
            assert_eq!(screen.contains("Draft cleared"), h > min, "{screen}");
            assert_eq!(screen.contains("AGENTS.md"), h == 8, "{screen}");
        }
    }
}

#[test]
fn cramped_docks_keep_the_busy_refusal_and_restore_the_workspace_notice_on_resize() {
    for (mode, min) in [(Mode::Inline, 4), (Mode::Fullscreen, 3)] {
        let mut app = TuiApp::new(22, min);
        app.set_mode(mode);
        app.session.workspace_notice = Some("AGENTS.md: invalid".into());
        app.activate(TurnId(1));
        app.ui.composer.insert("!echo draft");
        app.key(Key::Enter);
        for h in [min, 8] {
            app.resize(22, h);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let screen = (0..h)
                .map(|y| row(&frame, y))
                .collect::<Vec<_>>()
                .join("\n");
            for required in ["Working", "Not run · still busy", "!echo draft"] {
                assert!(screen.contains(required), "{screen}");
            }
            assert_eq!(screen.contains("AGENTS.md"), h > min, "{screen}");
        }
    }
}

#[test]
fn phone_docks_reserve_the_caret_failure_and_primary_action_before_chrome() {
    for w in 22..=42 {
        for mode in [Mode::Inline, Mode::Fullscreen] {
            let mut app = TuiApp::new(w, 6);
            app.set_mode(mode);
            app.ui.composer.insert(&"many lines\n".repeat(20));
            app.ui.status = Some("Failed to save the current session in this folder".into());
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            assert!(frame.cursor().is_some());
            assert!((0..6).any(|y| row(&frame, y).contains("Failed to save")));
            app.open_menu(
                MenuScreen::Models(Default::default()),
                vec![crate::PickerRow {
                    id: Choice::Model("local/test".into()),
                    label: "local/test".into(),
                    available: true,
                }],
                None,
            );
            app.session.menu.as_mut().unwrap().warning = Some("Save failed".into());
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let screen = (0..6)
                .map(|y| row(&frame, y))
                .collect::<Vec<_>>()
                .join("\n");
            for required in ["test", "Save failed", "Enter select", "Esc"] {
                assert!(
                    screen.contains(required),
                    "{w}: missing {required}:\n{screen}"
                );
            }
        }
    }
}

#[tokio::test]
async fn searchable_menus_share_clear_back_and_cancel_keys_and_hints() {
    let mut app = TuiApp::new(120, 24);
    let hints = |app: &mut TuiApp| {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        row(&frame, layout.footer.start)
    };
    app.scoped_models(&()).await.unwrap();
    let scoped = app.session.menu.take().unwrap().screen;
    for screen in [
        MenuScreen::Models(Default::default()),
        scoped,
        MenuScreen::ModelProvider,
        MenuScreen::Settings,
        MenuScreen::Sessions(Default::default()),
        MenuScreen::Fork,
        MenuScreen::Tree { loading: true },
        MenuScreen::Providers,
        MenuScreen::Login,
        MenuScreen::Logout,
        MenuScreen::Commands,
        MenuScreen::Changes,
        MenuScreen::Prompts,
        MenuScreen::Help,
        MenuScreen::SessionInfo,
    ] {
        app.open_menu(screen, vec![], None);
        let kind = app.session.menu.as_ref().unwrap().title();
        for key in [Key::Escape, Key::Ctrl('u')] {
            app.key(Key::Char('x'));
            assert!(hints(&mut app).contains("Esc clear"), "{kind:?}");
            app.key(key);
            assert!(
                app.session.menu.as_ref().unwrap().query.is_empty(),
                "{kind:?}"
            );
            assert!(hints(&mut app).contains("Esc close"), "{kind:?}");
        }
        app.key(Key::Char('x'));
        app.key(Key::Ctrl('c'));
        assert!(app.session.menu.is_none(), "{kind:?}");
    }
}

#[test]
fn model_save_requires_a_painted_enabled_match_and_hints_follow_the_filter() {
    let mut app = TuiApp::new(80, 40);
    let mut out = ShadowDiff::new(Vec::new());
    let mut decoder = crate::Decoder::default();
    let mut feed = |app: &mut TuiApp, bytes: &[u8]| {
        for event in decoder.feed(bytes) {
            app.step(event, None).unwrap();
        }
    };
    let mut hints = |app: &mut TuiApp| {
        app.render(Instant::now(), &mut out).unwrap();
        app.dock_layout()
            .footer
            .map(|y| row(out.shadow().unwrap(), y))
            .collect::<Vec<_>>()
            .join("\n")
    };
    app.open_menu(
        MenuScreen::Models(Default::default()),
        ["one", "two", "offline"]
            .into_iter()
            .map(|name| crate::PickerRow {
                id: Choice::Model(format!("local/{name}")),
                label: format!("local/{name}"),
                available: name != "offline",
            })
            .collect(),
        None,
    );
    assert!(hints(&mut app).contains("Ctrl+S pin default"));
    feed(&mut app, b"offline");
    let disabled = hints(&mut app);
    assert!(disabled.contains("Unavailable") && !disabled.contains("Ctrl+S"));
    feed(&mut app, b"\x13\x05\rzzz");
    assert_eq!(app.next_action(), Some(crate::Action::ScopedModels));
    let empty = hints(&mut app);
    assert!(!empty.contains("Enter") && !empty.contains("Ctrl+S"));
    feed(&mut app, b"\x13\x15two\x13");
    assert_eq!(app.next_action(), None);
    assert!(hints(&mut app).contains("Ctrl+S pin default"));
    feed(&mut app, b"\x13");
    assert_eq!(
        app.next_action(),
        Some(crate::Action::SaveDefaultModel {
            id: "local/two".into(),
            before: None,
        })
    );
}

#[test]
fn menus_preserve_the_inline_screen_and_caret() {
    let run = |opens| {
        let mut app = TuiApp::new(42, 35);
        let mut out = ShadowDiff::new(Vec::new());
        out.set_inline_origin(Some((0, 34)));
        let paint = |app: &mut TuiApp, out: &mut ShadowDiff<Vec<u8>>| {
            app.render(Instant::now(), out).unwrap();
        };
        paint(&mut app, &mut out);
        for _ in 0..opens {
            app.ui.composer.insert("/settings");
            app.submit_command(false);
            paint(&mut app, &mut out);
            app.step(TermEvent::Key(Key::Escape), None).unwrap();
            paint(&mut app, &mut out);
            app.step(TermEvent::Key(Key::Char('a')), None).unwrap();
            paint(&mut app, &mut out);
            app.step(TermEvent::Key(Key::Ctrl('r')), None).unwrap();
            assert!(app.session.menu.is_some());
            paint(&mut app, &mut out);
            app.step(TermEvent::Key(Key::Escape), None).unwrap();
            paint(&mut app, &mut out);
            assert_eq!(app.composer().text(), "a");
            app.step(TermEvent::Key(Key::Backspace), None).unwrap();
        }
        app.step(TermEvent::Key(Key::Char('x')), None).unwrap();
        paint(&mut app, &mut out);
        assert_eq!(app.mode(), Mode::Inline);
        let mut term = vt100::Parser::new(35, 42, 100);
        for i in 1..=34 {
            term.process(format!("shell-{i}\r\n").as_bytes());
        }
        term.process(&out.into_inner());
        assert!(!term.screen().alternate_screen());
        assert!(term.screen().contents().contains("shell-34"));
        (term.screen().cursor_position(), term.screen().contents())
    };
    assert_eq!(run(3), run(0));
}

#[test]
fn settings_pages_use_the_new_height_before_a_resize_repaints() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(48, 28);
        app.set_mode(mode);
        app.ui.composer.insert("/settings");
        app.submit_command(false);
        let layout = app.dock_layout();
        app.frame(&layout);
        for (height, key) in [(8, Key::PageDown), (28, Key::PageUp)] {
            if height == 28 {
                app.step(TermEvent::Key(Key::End), None).unwrap();
            }
            app.step(TermEvent::Resize(48, height), None).unwrap();
            app.step(TermEvent::Key(key), None).unwrap();
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let Body::Picker { list, .. } = &layout.dock.as_ref().unwrap().body else {
                panic!()
            };
            let picker = &app.session.menu.as_ref().unwrap().picker;
            let expected = if height == 8 {
                list.len() + 1
            } else {
                picker.len().saturating_sub(list.len()).max(1)
            };
            assert_eq!(picker.visible().len(), list.len());
            assert_eq!(picker.position().unwrap().0, expected);
            let label = &picker.selected().unwrap().label;
            assert!(list.clone().any(|y| row(&frame, y).contains(label)));
        }
    }
}

#[test]
fn search_disclosure_and_shortcuts_follow_the_highlight_at_desktop_and_phone_sizes() {
    for (w, h) in [(100, 32), (48, 20)] {
        let mut app = TuiApp::new(w, h);
        app.set_mode(Mode::Fullscreen);
        app.ui.editable_tools.push(crate::ToolSetting::WebSearch);
        app.ui.search_settings = Some(ion_harness::SearchStatus::default());
        app.ui.composer.insert("/settings");
        app.submit_command(false);
        app.change_setting(crate::app::commands::Setting::SearchProviders, None);
        let mut out = ShadowDiff::new(Vec::new());
        let mut check = |app: &mut TuiApp, label: &str, exit: &str, reorder: bool| {
            app.render(Instant::now(), &mut out).unwrap();
            let layout = app.dock_layout();
            let frame = out.shadow().unwrap();
            let Body::Picker {
                list, description, ..
            } = layout.dock.unwrap().body
            else {
                panic!()
            };
            assert!(
                list.clone()
                    .map(|y| row(frame, y))
                    .any(|s| s.contains('›') && s.contains(label)),
                "{w} {label}: {:?}",
                list.map(|y| row(frame, y)).collect::<Vec<_>>()
            );
            assert_eq!(description.len(), if w == 48 { 2 } else { 1 });
            let notice = description
                .map(|y| row(frame, y).trim().to_owned())
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                notice,
                "Each fallback may receive the query and incur charges."
            );
            let hints = layout.footer.map(|y| row(frame, y)).collect::<Vec<_>>();
            assert!(
                hints[0].contains(exit) && hints[0].contains("Ctrl+S save"),
                "{hints:?}"
            );
            assert_eq!(hints.len(), if w == 48 && reorder { 2 } else { 1 });
            assert_eq!(
                hints.last().unwrap().contains("Alt+↑↓ reorder"),
                reorder,
                "{hints:?}"
            );
        };
        check(&mut app, "1. Native", "Esc back", false);
        let key = |app: &mut TuiApp, k| app.step(TermEvent::Key(k), None).unwrap();
        for c in "firecrawl".chars() {
            key(&mut app, Key::Char(c));
        }
        check(&mut app, "+ Firecrawl", "Esc clear", false);
        key(&mut app, Key::Enter);
        check(&mut app, "2. Firecrawl", "Esc clear", true);
        key(&mut app, crate::app::keys::MOVE_UP);
        check(&mut app, "1. Firecrawl", "Esc clear", true);
        key(&mut app, Key::Escape);
        check(&mut app, "1. Firecrawl", "Esc back", true);
        for c in "parallel fast".chars() {
            key(&mut app, Key::Char(c));
        }
        check(&mut app, "+ Parallel Fast · metered", "Esc clear", false);
        key(&mut app, Key::Enter);
        check(&mut app, "3. Parallel Fast · metered", "Esc clear", true);
    }
}

#[test]
fn settings_filter_by_section_without_toggling() {
    for (query, count, first) in [
        ("tools", 5, "Code Mode"),
        ("display", 4, "Group tool calls"),
        ("status", 4, "Show tokens"),
        ("context", 2, "Auto-compaction"),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert("/settings");
        app.submit_command(false);
        for c in query.chars() {
            app.key(Key::Char(c));
        }
        let menu = app.session.menu.as_ref().unwrap();
        assert_eq!(menu.picker.len(), count);
        assert_eq!(menu.picker.rows()[0].label, first);
        assert!(app.next_action().is_none());
    }
}

#[test]
fn narrow_settings_explain_the_selected_action_and_launch_locks() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(22, 18);
        app.set_mode(mode);
        app.ui.composer.insert("/settings");
        app.submit_command(false);
        let help = |app: &mut TuiApp| {
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let Body::Picker { description, .. } = layout.dock.unwrap().body else {
                panic!()
            };
            description
                .map(|y| row(&frame, y).trim().to_owned())
                .collect::<Vec<_>>()
                .join(" ")
                .trim()
                .to_owned()
        };
        assert_eq!(help(&mut app), "Code Mode is fixed by launch options");
        for c in "inline diffs".chars() {
            app.key(Key::Char(c));
        }
        assert_eq!(
            help(&mut app),
            "Show edit and write previews. Ctrl+O expands tool output."
        );
        app.session.menu.as_mut().unwrap().warning = Some("Settings could not be saved".into());
        assert_eq!(help(&mut app), "Settings could not be saved");
    }
}

#[test]
fn settings_filter_and_help_stay_put_as_results_narrow() {
    for (mode, width) in [Mode::Inline, Mode::Fullscreen]
        .into_iter()
        .flat_map(|mode| [24, 48].map(|width| (mode, width)))
    {
        let mut app = TuiApp::new(width, 17);
        app.set_mode(mode);
        app.ui.composer.insert("/settings");
        app.submit_command(false);
        let position = |app: &mut TuiApp| {
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let Body::Picker {
                list, description, ..
            } = &layout.dock.unwrap().body
            else {
                panic!()
            };
            (frame.cursor().unwrap().1, list.clone(), description.clone())
        };
        let initial = position(&mut app);
        for c in "groupz".chars() {
            app.key(Key::Char(c));
            assert_eq!(position(&mut app), initial);
        }
        assert!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .is_none()
        );
        app.key(Key::Escape);
        assert_eq!(position(&mut app), initial);
    }
}

#[test]
fn settings_toggle_in_place_with_keys_and_escape_clears_the_filter_first() {
    let mut app = TuiApp::new(90, 24);
    app.set_mode(Mode::Fullscreen);
    app.session.usage.totals = ion_ai::Usage {
        input: 12,
        output: 5,
        cache_read: 6,
        ..Default::default()
    };
    app.session.usage.last = Some(app.session.usage.totals);
    let mut out = ShadowDiff::new(Vec::new());
    let mut render = |app: &mut TuiApp| {
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        (0..frame.size().1)
            .map(|y| row(frame, y))
            .collect::<Vec<_>>()
    };
    let key = |app: &mut TuiApp, k| app.step(TermEvent::Key(k), None).unwrap();
    app.ui.composer.insert("/settings");
    app.submit_command(false);
    for _ in 0..5 {
        key(&mut app, Key::Down);
    }
    let rows = render(&mut app);
    assert!(rows.iter().any(|s| s.contains("Settings (6/")));
    assert!(
        rows.iter()
            .any(|s| s.contains("Group tool calls") && s.trim_end().ends_with("[on]"))
    );
    assert!(
        rows.iter()
            .any(|s| s.contains("Group calls from the same model response"))
    );

    key(&mut app, Key::Char(' '));
    assert!(!app.ui.tool_display.grouped);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::SaveUiPrefs(app.ui_prefs()))
    );
    key(&mut app, Key::Down);
    render(&mut app);
    key(&mut app, Key::Left);
    assert!(!app.ui.tool_display.inline_diffs);
    key(&mut app, Key::Left);
    assert!(!app.ui.tool_display.inline_diffs);
    for _ in 0..3 {
        key(&mut app, Key::Down);
    }
    render(&mut app);
    key(&mut app, Key::Right);
    assert!(app.ui.status_options.show_tokens);

    for c in "cache".chars() {
        key(&mut app, Key::Char(c));
    }
    let rows = render(&mut app);
    assert_eq!(app.session.menu.as_ref().unwrap().query, "cache");
    assert!(
        rows.iter()
            .any(|s| s.contains("Show the last request’s cache hit rate"))
    );
    key(&mut app, Key::Enter);
    assert!(app.ui.status_options.show_cache_hit);
    assert_eq!(app.session.menu.as_ref().unwrap().query, "cache");
    assert!(!render(&mut app).last().unwrap().contains("CH"));
    key(&mut app, Key::Ctrl('t'));
    assert!(app.ui.thinking);
    assert_eq!(app.session.menu.as_ref().unwrap().query, "cache");
    key(&mut app, Key::Escape);
    assert!(app.session.menu.as_ref().unwrap().query.is_empty());
    key(&mut app, Key::Escape);
    assert!(app.session.menu.is_none());
    assert!(
        render(&mut app)
            .last()
            .unwrap()
            .contains("↑12 ↓5 · CH50.0%")
    );
    key(&mut app, Key::Ctrl('t'));
    assert!(!app.ui.thinking);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::SaveUiPrefs(app.ui_prefs()))
    );
}

#[test]
fn settings_scroll_between_filter_and_help_and_keep_options_aligned() {
    let mut app = TuiApp::new(80, 24);
    app.ui.editable_tools.push(crate::ToolSetting::CodeExec);
    app.set_mode(Mode::Fullscreen);
    app.ui.composer.insert("/settings");
    app.submit_command(false);
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap().clone();
    let rows: Vec<_> = (0..frame.size().1).map(|y| row(&frame, y)).collect();
    assert!(rows.iter().any(|s| s.contains("Settings (1/15)")));
    assert!(rows.iter().any(|s| s.contains("Subagents")));
    let filter = rows
        .iter()
        .position(|s| s.contains("Type to filter"))
        .unwrap();
    let help = rows
        .iter()
        .position(|s| s.contains("Use Python to combine"))
        .unwrap();
    for i in [filter - 1, filter + 1, help - 1] {
        assert!(rows[i].trim().is_empty(), "{rows:?}");
    }
    assert_eq!(help - filter - 3, 12);
    let grouping = rows
        .iter()
        .position(|s| s.contains("Group tool calls"))
        .unwrap();
    let tokens = rows.iter().position(|s| s.contains("Show tokens")).unwrap();
    let w = usize::from(frame.size().0);
    let x = rows[tokens].find("[off]  on").unwrap();
    assert_eq!(rows[grouping].find(" off  [on]"), Some(x));
    assert_eq!(frame.cells()[grouping * w + x + 1].style, DIM);
    assert_eq!(frame.cells()[grouping * w + x + 7].style, BOLD);
    assert_eq!(frame.cells()[tokens * w + x + 1].style, BOLD);
    assert_eq!(frame.cells()[tokens * w + x + 7].style, DIM);
    assert_eq!(frame.cells()[(filter + 2) * w + 3].style, SELECT);
    assert!(rows[filter + 2].starts_with(" › Code Mode"));
    assert!(rows[filter].starts_with(" Type to filter"));
    app.key(Key::Up);
    let picker = &app.session.menu.as_ref().unwrap().picker;
    assert_eq!(picker.position(), Some((picker.len(), picker.len())));
    let layout = app.dock_layout();
    let last = app.frame(&layout);
    assert!((0..24).any(|y| row(&last, y).starts_with(" › Compaction hints")));
    app.key(Key::Down);
    let picker = &app.session.menu.as_ref().unwrap().picker;
    assert_eq!(picker.position(), Some((1, picker.len())));

    // Narrow layouts retain the current value and the lock state.
    app.resize(32, 24);
    app.ui.auto_compact_locked = true;
    app.ui.hints_override = Some(true);
    app.ui.composer.insert("/settings");
    app.submit_command(false);
    app.key(Key::Down);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!((0..24).any(|y| {
        let line = row(&frame, y);
        line.contains("› Subagents") && line.contains("[off]  on") && line.trim_end().ends_with('*')
    }));
    app.key(Key::End);
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap().clone();
    let rows: Vec<_> = (0..frame.size().1).map(|y| row(&frame, y)).collect();
    let lock_col = |label: &str| {
        let line = rows.iter().find(|s| s.contains(label)).unwrap();
        assert!(line.contains("[on]") || line.contains("[off]"), "{line}");
        line[..line.find('*').unwrap()].chars().count()
    };
    assert_eq!(lock_col("Auto-compaction"), lock_col("Compaction"));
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
            assert_eq!(app.history_height(), 7);
        } else {
            assert_eq!(layout.live.start, 7);
        }
        let mut out = ShadowDiff::new(Vec::new());
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        assert_eq!(frame.cursor(), Some((2, 9)));
        assert!(row(frame, 7).trim().is_empty());
        assert!(row(frame, 8).starts_with('─'));
        assert!(row(frame, 9).starts_with(" /"));
        assert!(row(frame, 10).starts_with('─'));
        assert!(row(frame, 11).starts_with(" › /model"));
        assert!(row(frame, 17).trim().is_empty());
        if mode == Mode::Inline {
            assert_eq!(app.ui.size.1 - app.dock_layout().live.start, 11);
        }
    }
}

#[tokio::test]
async fn footer_reserves_adaptive_and_cramped_rows_on_both_surfaces() {
    use ion_agent::{ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};
    use ion_ai::{Effort, Usage};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("a-long-parent-that-does-not-fit/project");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    std::fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let session = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("desktop".into()),
            model: ModelId("qwen4-35b-a3b".into()),
        },
    )
    .effort(Effort::High)
    .cwd(cwd)
    .context_window(262_000)
    .build()
    .unwrap()
    .open_or_create(dir.path().join("history.db"))
    .await
    .unwrap();
    let ws = "project (main)";
    let left = format!("{ws} · $0.039");
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(80, 24);
        app.set_mode(mode);
        app.session.snapshot = crate::app::session::Snapshot::read(&session, &())
            .await
            .unwrap();
        app.session.snapshot.set_branch(crate::app::session::branch(
            &app.session.snapshot.settings.as_ref().unwrap().cwd,
        ));
        app.session.usage.totals = Usage {
            input: 210_000,
            cache_read: 155_400,
            ..Usage::default()
        };
        app.session.usage.last = Some(app.session.usage.totals);
        app.session.usage.cost_usd = 0.039;
        for (w, h, n) in [(80, 24, 1), (52, 8, 2), (40, 8, 2), (40, 7, 1)] {
            app.ui.status_options = crate::StatusOptions {
                show_tokens: w < 80,
                show_cache_hit: w < 80,
                ..Default::default()
            };
            app.resize(w, h);
            let layout = app.dock_layout();
            assert_eq!(layout.footer, h - n..h);
            assert_eq!(layout.live.end, h - n - 4);
            let frame = app.frame(&layout);
            assert!(row(&frame, h - n - 4).trim().is_empty());
            assert_eq!(frame.cursor(), Some((1, h - n - 2)));
            let hint = if w >= 52 {
                "Enter send · / commands · Ctrl+L model"
            } else {
                "/ commands · Ctrl+L model"
            };
            let rule = format!("─── {hint} ");
            let tail = "─".repeat(usize::from(w) - rule.chars().count());
            assert_eq!(row(&frame, h - n - 1), format!("{rule}{tail}"));
            let top = row(&frame, h - n);
            let bottom = row(&frame, h - 1);
            match (w, n) {
                (80, _) => {
                    let right = "80.2%/262k · desktop/qwen4-35b-a3b · high";
                    let pad = usize::from(w - 2) - left.chars().count() - right.chars().count();
                    assert_eq!(top, format!(" {left}{:pad$}{right} ", ""));
                }
                (_, 2) => {
                    assert!(
                        top.trim().starts_with(ws) && top.trim().ends_with("qwen4-35b-a3b · high"),
                        "{top}"
                    );
                    assert!(
                        bottom.trim().starts_with("$0.039")
                            && bottom.trim().ends_with("80.2%/262k"),
                        "{bottom}"
                    );
                }
                _ => assert!(!bottom.contains('$') && bottom.contains("qwen4-35b-a3b · high")),
            }
            let text = row(&frame, h - 1);
            let (before, _) = text.split_once("80.2%/262k").unwrap();
            let x = before.chars().count();
            assert_eq!(frame.cells()[usize::from((h - 1) * w) + x].style, WARN);
        }
        for w in [40, 32, 24, 36] {
            app.resize(w, 44);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let rows = layout
                .footer
                .clone()
                .map(|y| row(&frame, y))
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 2);
            assert!(rows[0].contains("high"), "{rows:?}");
            assert!(rows[1].contains("$0.039"), "{rows:?}");
            let x = rows[1].split_once("80.2%/262k").unwrap().0.chars().count();
            assert_eq!(frame.cursor(), Some((1, layout.footer.start - 2)));
            assert_eq!(frame.cells()[43 * usize::from(w) + x].style, WARN);
        }
        app.ui.status_options = crate::StatusOptions::default();
        app.resize(80, 24);
        assert_eq!(app.dock_layout().footer, 23..24);
        app.resize(32, 8);
        app.open_menu(
            MenuScreen::Models(Default::default()),
            vec![crate::PickerRow {
                id: Choice::Model("local/test".into()),
                label: "local/test".into(),
                available: true,
            }],
            None,
        );
        let layout = app.dock_layout();
        assert_eq!(layout.footer, 7..8);
        let hint = row(&app.frame(&layout), 7);
        assert!(
            hint.contains("Enter select") && hint.contains("Esc close") && !hint.contains("Ctrl+S"),
            "{hint}"
        );
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn footer_shows_only_active_badges_and_tracks_local_followups() {
    use ion_agent::{CompactionPolicy, ModelId, ModelRef, ProviderId, Runtime, ScriptedProvider};

    struct Host;
    impl crate::TuiHost for Host {
        fn execution_access(&self) -> Option<ion_harness::Access> {
            Some(ion_harness::Access::ReadOnly)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("a-long-parent-that-does-not-fit/project");
    std::fs::create_dir_all(&cwd).unwrap();
    let s = Runtime::builder(
        ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("fixture".into()),
            model: ModelId("model".into()),
        },
    )
    .cwd(cwd)
    .compaction(CompactionPolicy {
        enabled: false,
        ..Default::default()
    })
    .context_window(262_144)
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let mut app = TuiApp::new(100, 24);
    app.session.snapshot = crate::app::session::Snapshot::read(&s, &Host)
        .await
        .unwrap();
    let footer = |app: &mut TuiApp| {
        let layout = app.dock_layout();
        row(&app.frame(&layout), 23)
    };
    assert!(footer(&mut app).starts_with(" project · read-only · ephemeral  "));
    app.step(TermEvent::Key(Key::Ctrl('t')), None).unwrap();
    app.activate(TurnId(1));
    app.queue_prompt("one".into(), true);
    app.queue_prompt("two".into(), true);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(!row(&frame, layout.dock.unwrap().top.unwrap()).contains("queued"));
    assert!(row(&frame, 23).trim_end().ends_with("model · default"));
    assert!(row(&frame, 23).contains("2 queued"));
    assert!(row(&frame, 23).contains("0.0%/262k (manual)"));
    app.settle(TurnId(1));
    assert!(footer(&mut app).starts_with(" project · read-only · ephemeral · 2 queued  "));
    s.close().await.unwrap();
}

#[test]
fn activity_keeps_the_rules_clear_at_narrow_widths() {
    for w in [13, 23, 80] {
        let mut app = TuiApp::new(w, 8);
        app.activate(TurnId(1));
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let dock = layout.dock.unwrap();
        let top = row(&frame, dock.top.unwrap());
        assert_eq!(
            top.trim_matches(['─', ' ']),
            if w < 15 { "⠋" } else { "⠋ Working" }
        );
        assert_eq!(row(&frame, dock.bottom.unwrap()), "─".repeat(w.into()));
    }
}

#[test]
fn stopping_times_the_stop_not_the_turn_and_keeps_the_draft_visible() {
    use std::time::Duration;
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.live(
        turn,
        ion_session::Seq(0),
        ion_session::LiveTail {
            active_tools: vec![ion_session::ActiveTool::new("bash: run tests")],
            ..Default::default()
        },
    );
    let mut out = ShadowDiff::new(Vec::new());
    let start = Instant::now();
    app.render(start, &mut out).unwrap();
    app.queue_prompt("local steer".into(), false);
    app.ui.composer.insert("unsent");
    app.key(Key::Escape);
    for secs in [0, 4] {
        app.render(start + Duration::from_secs(19 + secs), &mut out)
            .unwrap();
        let frame = out.shadow().unwrap();
        let screen: String = frame.cells().iter().map(|cell| cell.ch).collect();
        assert!(
            screen.contains(&format!("Stopping bash · {secs}s")),
            "{screen}"
        );
        assert!(screen.contains("local steer") && screen.contains("unsent"));
        assert!(!screen.contains("Stopped") && !screen.contains("Working"));
    }
}

#[test]
fn conversation_warnings_survive_feedback_but_not_dismissal_or_a_new_turn() {
    use ion_agent::Notice;
    let mut app = TuiApp::new(80, 18);
    app.notice(Notice::CompactionFailed("offline".into()))
        .unwrap();
    app.key(Key::Ctrl('o'));
    for feedback in [
        "Tool output expanded",
        "Thinking level: high",
        "Selection saved",
    ] {
        app.ui.status = Some(feedback.into());
        let rows = app.status_rows(2, true);
        assert_eq!(rows[0].text(), "Compaction failed: offline");
        assert_eq!(rows[1].text(), feedback);
        assert_eq!(
            app.status_rows(1, true)[0].text(),
            "Compaction failed: offline"
        );
    }
    app.key(Key::Char('x'));
    assert!(app.ui.status.is_none());
    assert!(app.session.warning.is_some());
    app.key(Key::Escape);
    assert!(app.session.warning.is_none() && app.session.armed.is_none());
    app.notice(Notice::Lagged { dropped: 2 }).unwrap();
    app.key(Key::Ctrl('o'));
    assert_eq!(
        app.status_rows(1, true)[0].text(),
        "Some session updates were missed"
    );
    app.activate(TurnId(2));
    assert!(app.session.warning.is_none());
}

#[test]
fn model_and_thinking_notices_are_dim_in_both_terminal_modes() {
    let mut app = TuiApp::new(48, 17);
    for mode in [Mode::Inline, Mode::Fullscreen] {
        app.set_mode(mode);
        for message in ["Model: lab/base", "Thinking level: high"] {
            app.ui.status = Some(message.into());
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let y = layout.status_top;
            assert_eq!(row(&frame, y).trim(), message);
            let start = usize::from(y) * 48 + 1;
            assert!(
                frame.cells()[start..start + message.len()]
                    .iter()
                    .all(|cell| cell.style == DIM)
            );
        }
    }
}

#[test]
fn queue_previews_are_bounded_and_do_not_edit_recalled_drafts() {
    let mut app = TuiApp::new(56, 24);
    app.activate(TurnId(1));
    app.queue_prompt("one\ntwo".into(), false);
    let long = "猫".repeat(60);
    app.queue_prompt(long.clone(), true);
    for i in 1..=4 {
        app.queue_prompt(i.to_string(), true);
    }
    let rows = app.status_rows(6, true);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].text(), "+3 more");
    assert_eq!(rows[0].text(), "Steer: one two");
    assert!(
        rows.iter()
            .flat_map(|row| &row.spans)
            .all(|span| span.style == DIM)
    );
    assert!(rows[1].text().starts_with("Follow-up: 猫"));
    assert!(rows[1].text().ends_with('…'));
    assert_eq!(rows[2].text(), "Follow-up: 1");
    for mode in [Mode::Inline, Mode::Fullscreen] {
        app.set_mode(mode);
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let rule = layout.dock.unwrap().top.unwrap();
        assert!(row(&frame, rule - 2).contains("+3 more"));
        assert!(row(&frame, rule - 1).trim().is_empty());
        assert!(row(&frame, rule).contains("Working"));
    }
    app.resize(16, 24);
    assert!(app.status_rows(6, true).is_empty());
    app.dequeue();
    assert_eq!(
        app.ui.composer.text(),
        format!("one\ntwo\n\n{long}\n\n1\n\n2\n\n3\n\n4")
    );
}

#[test]
fn pending_message_wraps_once_and_leaves_the_composer_separate() {
    let mut app = TuiApp::new(48, 16);
    app.activate(TurnId(1));
    app.queue_prompt("First line\r\nSecond line\nThird".into(), false);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let top = layout.dock.unwrap().top.unwrap();
    assert!(!row(&frame, top - 4).contains("Queued:"));
    assert_eq!(row(&frame, top - 3).trim_end(), " Steer: First line");
    assert_eq!(row(&frame, top - 2).trim_end(), "        Second line…");
    assert!(row(&frame, top - 1).trim().is_empty());
    assert!(row(&frame, top).contains("Working"));
}

#[test]
fn queue_preview_marks_a_word_cut_off_after_a_full_line() {
    let mut app = TuiApp::new(48, 20);
    app.activate(TurnId(1));
    let word = "x".repeat(48 - 2 - "Steer: ".len());
    app.queue_prompt(format!("{word} hidden"), false);
    app.queue_prompt("next".into(), false);
    assert!(app.status_rows(6, true)[0].text().ends_with('…'));
}

#[test]
fn phone_previews_and_status_wrap_at_word_boundaries() {
    let mut app = TuiApp::new(32, 20);
    app.activate(TurnId(1));
    app.queue_prompt("Keep these words together".into(), false);
    app.ui.status = Some("The selected model is currently unavailable".into());
    let rows = app.status_rows(6, true);
    assert_eq!(
        rows.iter().map(Row::text).collect::<Vec<_>>(),
        [
            "The selected model is",
            "currently unavailable",
            "Steer: Keep these words",
            "       together"
        ]
    );
}

#[test]
fn phone_queue_preview_counts_graphemes_not_scalars() {
    let mut app = TuiApp::new(22, 24);
    app.activate(TurnId(1));
    let word = "e\u{301}".repeat(10);
    app.queue_prompt(format!("{word} tail"), false);
    for w in [22, 48, 22] {
        app.resize(w, 24);
        let rows = app.status_rows(4, true);
        let text = rows.iter().map(Row::text).collect::<String>();
        assert!(text.starts_with(&format!("Steer: {word}")), "{text}");
        assert!(text.ends_with("tail"), "{text}");
    }
}

#[test]
fn deferred_transcript_input_is_never_part_of_the_queue() {
    use ion_session::{Entry, Record, Seq, WallMs};
    for w in [100, 22] {
        let mut app = TuiApp::new(w, 18);
        let turn = TurnId(1);
        app.activate(turn);
        app.committed(
            &Record {
                seq: Seq(1),
                entry: Entry::SteerAdmitted {
                    turn,
                    key: None,
                    wall_ms: WallMs(0),
                    input: ion_ai::Message {
                        role: ion_ai::Role::User,
                        parts: vec![ion_ai::ContentPart::Text("first".into())],
                    },
                },
            },
            false,
            &(),
        );
        app.queue_prompt("second".into(), false);
        app.queue_prompt("third".into(), true);
        let capture = |app: &mut TuiApp| {
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            (0..18)
                .map(|y| row(&frame, y))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let screen = capture(&mut app);
        assert_eq!(app.session.transcript.queued_steers().len(), 1);
        assert!(screen.contains("Accepted: first"), "{screen}");
        let (count, next) = if w == 22 {
            ("2 unsent", "Next: third")
        } else {
            ("2 queued", "Follow-up: third")
        };
        for label in ["Steer: second", next, count, "Alt+↑ restore unsent"] {
            assert!(screen.contains(label), "missing {label}:\n{screen}");
        }
        app.dequeue();
        assert_eq!(app.ui.composer.text(), "second\n\nthird");
        let screen = capture(&mut app);
        assert_eq!(app.queued(), 0);
        assert!(
            screen.contains("Accepted: first") && !screen.contains("1 queued"),
            "{screen}"
        );
        assert!(!screen.contains("Alt+↑"), "{screen}");
        app.resize(80, 5);
        app.session.warning = Some("Save failed".into());
        for mode in [Mode::Inline, Mode::Fullscreen] {
            app.set_mode(mode);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            assert!((0..5).any(|y| row(&frame, y).contains("Accepted: first")));
            assert!((0..5).any(|y| row(&frame, y).contains("Save failed")));
        }
    }
}

#[test]
fn narrow_activity_keeps_the_queue_count_in_the_footer() {
    let mut app = TuiApp::new(40, 8);
    app.activate(TurnId(1));
    app.queue_prompt("follow up".into(), true);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 7).contains("1 unsent"));
    let all: String = frame.cells().iter().map(|c| c.ch).collect();
    assert_eq!(all.matches("1 unsent").count(), 1);
}

#[test]
fn grouped_results_leave_room_for_the_next_tool_preview() {
    let preview = |app: &TuiApp, cap| {
        app.session
            .live_rows
            .window_rows(&app.inline_window(cap))
            .cloned()
            .collect::<Vec<_>>()
    };
    use ion_session::{Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus};

    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.committed(
        &crate::app::inline::batch_record(turn, &["read"; 10]),
        false,
        &(),
    );
    app.session.next_item = 1;
    for n in 1..=8 {
        let seq = Seq(n + 1);
        app.committed(
            &Record {
                seq,
                entry: Entry::ToolResult {
                    evidence: Default::default(),
                    turn,
                    occ: OccurrenceId {
                        seq: Seq(1),
                        idx: n as u16 - 1,
                    },
                    call_id: n.to_string(),
                    tool: "read".into(),
                    status: ToolStatus::Ok,
                    model_view: "file data".into(),
                    scratch: None,
                    artifact: None,
                    compact: None,
                    images: Vec::new(),
                },
            },
            false,
            &(),
        );
    }
    assert_eq!(app.open_group_rows(6).rows.len(), 6);
    app.live(
        turn,
        Seq(9),
        LiveTail {
            active_tools: vec![ion_session::ActiveTool::new("bash: echo next")],
            ..LiveTail::default()
        },
    );
    app.update_live(Paint::Stream);
    let pending = preview(&app, 6);
    assert_eq!(pending.len(), 6);
    assert_eq!(pending[0].text(), "• 10 reads");
    assert!(pending[1..5].iter().all(|row| row.text() == "├ Read"));
    // A speculative label with no occurrence must not join the recorded batch.
    assert_eq!(pending[5].text(), "• Bash echo next");

    app.live(
        turn,
        Seq(9),
        LiveTail {
            active_tools: ["read: a.rs", "read: b.rs"]
                .into_iter()
                .enumerate()
                .map(|(i, label)| ion_session::ActiveTool {
                    occ: Some(OccurrenceId {
                        seq: Seq(1),
                        idx: 8 + i as u16,
                    }),
                    ..ion_session::ActiveTool::new(label)
                })
                .collect(),
            ..LiveTail::default()
        },
    );
    app.update_live(Paint::Stream);
    let rows = preview(&app, 6);
    assert_eq!(
        rows[3..].iter().map(Row::text).collect::<Vec<_>>(),
        ["├ Read", "├ Read a.rs", "└ Read b.rs"]
    );
    assert_eq!(preview(&app, 1)[0].text(), "• Read a.rs");
    assert_eq!(
        preview(&app, 2).iter().map(Row::text).collect::<Vec<_>>(),
        ["• 10 reads", "├ Read a.rs"]
    );
    // The same batch in a following viewport must not start with an
    // orphaned branch, even when all the completed siblings have scrolled off.
    app.set_mode(Mode::Fullscreen);
    for (height, expected) in [
        (6, vec!["• Read a.rs"]),
        (7, vec!["• 10 reads", "├ Read a.rs"]),
        (8, vec!["• 10 reads", "├ Read a.rs", "└ Read b.rs"]),
    ] {
        app.resize(80, height);
        app.update_live(Paint::Stream);
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let shown: Vec<_> = layout
            .live
            .clone()
            .map(|y| row(&frame, y).trim().to_owned())
            .collect();
        assert_eq!(shown, expected);
    }
    app.resize(80, 24);
    app.set_mode(Mode::Viewer);
    app.update_live(Paint::Stream);
    assert_eq!(
        app.session.live_rows.slices()[5]
            .iter()
            .map(Row::text)
            .collect::<Vec<_>>(),
        ["• Read a.rs", "• Read b.rs"]
    );
    app.set_mode(Mode::Inline);
    app.update_live(Paint::Stream);
    assert_eq!(preview(&app, 6)[0].text(), "• 10 reads");

    app.live(
        turn,
        Seq(9),
        LiveTail {
            active_tools: vec![ion_session::ActiveTool {
                occ: None,
                label: "bash: echo next".into(),
                output: "oldest\nbuilding A\nbuilding B\nlatest".into(),
            }],
            ..LiveTail::default()
        },
    );
    app.update_live(Paint::Stream);
    assert_eq!(preview(&app, 6), pending);
    assert_eq!(
        preview(&app, 2).iter().map(Row::text).collect::<Vec<_>>(),
        ["• 10 reads", "• Bash echo next"]
    );
    let rows = preview(&app, 12);
    assert_eq!(rows[11].text(), "  │ latest");
    assert!(!rows.iter().any(|row| row.text().contains("oldest")));
}

#[test]
fn compact_pages_match_the_frame_without_scrolling_during_measurement() {
    use ion_session::{ActiveTool, LiveTail, Seq};

    let mut app = TuiApp::new(110, 26);
    app.activate(TurnId(1));
    app.live(
        TurnId(1),
        Seq(0),
        LiveTail {
            active_tools: vec![ActiveTool::new("bash: cargo test")],
            ..Default::default()
        },
    );
    app.ui.composer.insert(&"x\n".repeat(10));
    app.step(TermEvent::Resize(110, 14), None).unwrap();
    let layout = app.draft_layout();
    assert_eq!(layout.input_len(), 2);
    assert_eq!(app.session.draft_window.range(11, 2), 0..2);
    app.frame(&layout);
    assert_eq!(app.session.draft_window.range(11, 2), 9..11);
    app.step(TermEvent::Key(Key::PageUp), None).unwrap();
    assert_eq!(app.ui.composer.layout().row, 8);
}

#[test]
fn narrow_resize_keeps_the_live_bash_block_out_of_scrollback() {
    use ion_session::{ActiveTool, LiveTail, Seq};
    use ion_tui::screen::PublicationUnit;

    let mut app = TuiApp::new(110, 26);
    app.activate(TurnId(1));
    app.ui.composer.insert(&"x".repeat(400));
    #[derive(Default)]
    struct Sink(std::cell::RefCell<Vec<u8>>);
    impl std::io::Write for &Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let mut out = ShadowDiff::new(&sink);
    out.set_geometry((110, 26));
    let mut preview = String::new();
    for i in 1..=3 {
        preview.push_str(&format!("STREAM_{i}\n"));
        app.live(
            TurnId(1),
            Seq(0),
            LiveTail {
                active_tools: vec![ActiveTool {
                    output: preview.clone(),
                    ..ActiveTool::new(format!("bash: {}", "command ".repeat(13)))
                }],
                ..Default::default()
            },
        );
        app.update_live(Paint::Stream);
        let layout = app.dock_layout();
        out.enter_inline(26 - layout.live.start).unwrap();
        out.paint(app.frame(&layout)).unwrap();
    }
    let wide = out.shadow().unwrap();
    let (x, y) = wide.cursor().unwrap();
    // vt100 crops on resize. Replay each hard line at the new width instead,
    // retaining any rows that escaped above the viewport before SIGWINCH.
    let mut term = vt100::Parser::new(26, 32, 128);
    let mut below = 0;
    for r in 0..26 {
        if r != 0 {
            term.process(b"\r\n");
        }
        let line = row(wide, r);
        term.process(line.trim_end().as_bytes());
        if r >= y {
            below += (width(line.trim_end(), 110).max(1).div_ceil(32)) as u16;
        }
    }
    let caret = (x % 32, 26 - below + x / 32);
    assert!(
        wide.cells()
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
            .contains("STREAM_3")
    );
    sink.0.take();
    term.process(format!("\x1b[{};{}H", caret.1 + 1, caret.0 + 1).as_bytes());
    app.resize(32, 26);
    app.update_live(Paint::Stream);
    let layout = app.dock_layout();
    out.set_geometry((32, 26));
    out.enter_inline(26 - layout.live.start).unwrap();
    out.clear_resized_dock(|| Some(caret)).unwrap();
    out.paint(app.frame(&layout)).unwrap();
    term.process(&sink.0.take());
    assert!(term.screen().contents().contains("STREAM_3"));
    out.enter_inline(4).unwrap();
    for line in ["• Bash", "STREAM_1", "STREAM_2", "STREAM_3", "STREAM_4"] {
        out.publish(
            PublicationUnit::Fixed(&[ion_tui::screen::Span::new(line, Style::default())]),
            0,
        )
        .unwrap()
        .unwrap();
    }
    out.paint(Frame::new(32, 26)).unwrap();
    term.process(&sink.0.take());
    term.screen_mut().set_size(26, 110);
    out.set_geometry((110, 26));
    out.clear_resized_dock(|| None).unwrap();
    out.paint(Frame::new(110, 26)).unwrap();
    term.process(&sink.0.take());
    let mut text = term.screen().contents();
    for i in 1..=128 {
        term.screen_mut().set_scrollback(i);
        if term.screen().scrollback() < i {
            break;
        }
        text.push_str(&term.screen().rows(0, 110).next().unwrap());
    }
    for marker in ["Bash", "STREAM_1", "STREAM_2", "STREAM_3", "STREAM_4"] {
        assert_eq!(text.matches(marker).count(), 1, "{text}");
    }
}

#[test]
fn following_a_running_tool_keeps_its_label_before_the_latest_output() {
    use ion_session::{ActiveTool, LiveTail, Seq};
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(48, 8);
        app.set_mode(mode);
        let turn = TurnId(1);
        app.activate(turn);
        app.live(
            turn,
            Seq(0),
            LiveTail {
                active_tools: vec![ActiveTool {
                    output: "early\nmiddle\nlatest".into(),
                    ..ActiveTool::new("bash: cargo test")
                }],
                ..Default::default()
            },
        );
        for h in [8, 7, 12, 8] {
            app.resize(48, h);
            app.update_live(Paint::Stream);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            let rows = layout
                .live
                .clone()
                .map(|y| row(&frame, y))
                .collect::<Vec<_>>();
            assert!(
                rows.iter()
                    .filter(|s| s.contains("Bash cargo test"))
                    .count()
                    == 1,
                "{mode:?} {rows:?}"
            );
            if rows.len() > 1 {
                assert!(
                    rows.iter()
                        .rfind(|s| !s.trim().is_empty())
                        .unwrap()
                        .contains("latest"),
                    "{mode:?} {rows:?}"
                );
            }
        }
        if mode == Mode::Fullscreen {
            app.scroll(-1);
            let layout = app.dock_layout();
            let frame = app.frame(&layout);
            assert!(
                layout
                    .live
                    .clone()
                    .any(|y| row(&frame, y).contains("early"))
            );
            assert!(!app.session.viewport.follow_tail());
        }
    }
}

#[test]
fn a_tall_draft_and_steer_do_not_displace_the_running_command() {
    let mut app = TuiApp::new(48, 17);
    let turn = TurnId(1);
    app.activate(turn);
    app.queue_prompt(
        "also check the failing test and report the exact reason".into(),
        false,
    );
    app.ui.composer.insert("draft\n2\n3\n4\n5\n6\nend");
    app.live(
        turn,
        ion_session::Seq(0),
        ion_session::LiveTail {
            active_tools: vec![ion_session::ActiveTool::new("bash: cargo test")],
            ..Default::default()
        },
    );
    for h in [17, 12, 10, 9, 8, 7, 17] {
        app.resize(48, h);
        app.update_live(Paint::Stream);
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let screen = (0..h)
            .map(|y| row(&frame, y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("Bash cargo test"), "{screen}");
        assert!(
            row(&frame, frame.cursor().unwrap().1).contains("end"),
            "{screen}"
        );
    }
}

#[test]
fn settled_draft_scrolls_before_consuming_the_gap_above_the_composer() {
    let mut app = TuiApp::new(48, 8);
    app.ui.composer.insert("draft\n2\n3\n4\n5\n6\nend");
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let top = layout.dock.unwrap().top.unwrap();
    assert!(top >= 2);
    assert!(row(&frame, top - 1).trim().is_empty());
    assert!(row(&frame, frame.cursor().unwrap().1).contains("end"));
}

#[test]
fn multiline_draft_releases_rows_after_rewrap_deletion_and_submission() {
    for mode in [Mode::Inline, Mode::Fullscreen] {
        let mut app = TuiApp::new(40, 20);
        app.set_mode(mode);
        let initial = app.dock_layout();
        let initial_cursor = app.frame(&initial).cursor().unwrap();
        app.ui.composer.insert(&"x".repeat(120));
        let wrapped = app.dock_layout();
        assert_eq!(wrapped.input_len(), 4);
        app.resize(160, 20);
        assert_eq!(app.dock_layout().input_len(), 1);
        app.resize(40, 20);
        app.ui.composer.insert("\n2\n3\n4\n5\n6\n7\n8");
        let tall = app.dock_layout();
        assert_eq!(tall.input_len(), 6);
        let frame = app.frame(&tall);
        assert_eq!(frame.cursor().unwrap().1, initial_cursor.1);
        assert!(row(&frame, initial_cursor.1 - 5).starts_with("↑"));
        app.ui.composer.replace(1..app.ui.composer.text().len(), "");
        let short = app.dock_layout();
        assert_eq!(short.input_len(), 1);
        assert_eq!(short.live, initial.live);
        let frame = app.frame(&short);
        assert!(row(&frame, initial_cursor.1).starts_with(" x"));
        app.ui.composer.insert("\nnext");
        assert_eq!(app.dock_layout().input_len(), 2);
        assert_eq!(app.ui.composer.take(), "x\nnext");
        let reset = app.dock_layout();
        assert_eq!(reset.live, initial.live);
        assert_eq!(app.frame(&reset).cursor(), Some(initial_cursor));
    }
}

#[test]
fn composer_slice_marks_overflow_and_keeps_the_cursor_visible() {
    let mut app = TuiApp::new(30, 12);
    app.ui
        .composer
        .insert("one\ntwo\nthree\nfour\nfive\nsix\nseven");
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert_eq!(frame.cursor(), Some((6, 9)));
    assert!(row(&frame, 5).starts_with("↑three"));
    assert!(row(&frame, 10).ends_with('─'));
    app.ui.composer.key(Key::Up);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 9).contains("seven"));
    assert_eq!(frame.cursor().unwrap().1, 8);
    for _ in 0..5 {
        app.ui.composer.key(Key::Up);
    }
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(row(&frame, 4).ends_with('─'));
    assert!(row(&frame, 5).starts_with(" one"));
    assert!(row(&frame, 9).starts_with('↓'));
}

#[test]
fn tmux_reflow_counts_wrapped_input_and_keeps_the_caret_visible() {
    for (w, h, lines, len) in [(120, 24, 3, 90), (90, 20, 4, 50), (220, 10, 1, 140)] {
        let mut app = TuiApp::new(w, h);
        app.ui.reflow_width = Some(22);
        app.ui.wrap_draft();
        app.ui.composer.insert(&format!(
            "{}caret",
            format!("{}\n", "q".repeat(len)).repeat(lines)
        ));
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        assert!(
            frame.reflow_rows(layout.live.end..h, 22) <= usize::from(h),
            "{w}x{h}"
        );
        assert!(row(&frame, frame.cursor().unwrap().1).contains("caret"));
        assert_eq!(layout.input_len(), if w == 220 { 1 } else { 3 });
        app.set_mode(Mode::Fullscreen);
        assert_eq!(app.ui.composer.wrap_width(), w - 2);
        assert_eq!(app.dock_layout().input_len(), lines + 1);
    }
}

#[test]
fn wide_inline_chrome_cannot_push_the_draft_into_tmux_history() {
    let mut app = TuiApp::new(220, 20);
    app.ui.reflow_width = Some(22);
    app.ui.composer.insert("draft-界");
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    assert!(frame.reflow_rows(layout.live.end..20, 22) <= 20);
    assert!(row(&frame, frame.cursor().unwrap().1).contains("draft-界"));

    app.set_mode(Mode::Fullscreen);
    assert!(app.dock_layout().dock.unwrap().bottom.is_some());
}

#[test]
fn live_tail_and_notices_take_only_the_room_above_the_chrome() {
    use ion_session::{LiveTail, Seq};

    let mut app = TuiApp::new(80, 15);
    app.activate(TurnId(1));
    app.live(
        TurnId(1),
        Seq(0),
        LiveTail {
            text: (0..20)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("  \n"),
            ..LiveTail::default()
        },
    );
    app.ui.status = Some("notice".into());
    app.update_live(Paint::Stream);
    let layout = app.dock_layout();
    // Compact chrome keeps all eight preview rows inside the reflow budget.
    assert_eq!(layout.live, 3..11);
    let frame = app.frame(&layout);
    assert!(row(&frame, 10).contains("line 19"));
    assert!(row(&frame, 12).starts_with(" notice"));
    assert!(frame.reflow_rows(layout.live.start..15, 32) <= 15);
    app.set_mode(Mode::Fullscreen);
    let layout = app.dock_layout();
    assert_eq!(layout.live, 0..9);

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
    use ion_agent::Notice;
    use ion_ai::{ContentPart, Message, Role, StopReason};
    use ion_session::{AttemptId, Entry, LiveTail, OccurrenceId, Record, Seq, ToolStatus};

    for mode in [Mode::Inline, Mode::Fullscreen, Mode::Viewer] {
        let mut app = TuiApp::new(40, 12);
        app.set_mode(mode);
        let turn = TurnId(1);
        app.notice(Notice::Committed(Record {
            seq: Seq(1),
            entry: Entry::ToolResult {
                evidence: Default::default(),
                turn,
                occ: OccurrenceId {
                    seq: Seq(0),
                    idx: 0,
                },
                call_id: "run".into(),
                tool: "bash".into(),
                status: ToolStatus::Ok,
                model_view: "tool output".into(),
                scratch: None,
                artifact: None,
                compact: None,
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
                layout
                    .inline_rows(&app.session.live_rows)
                    .map(Row::text)
                    .collect::<Vec<_>>(),
                ["", "Reply"]
            );
        }
        let streamed = app.frame(&layout);
        let reply = layout
            .live
            .clone()
            .find(|&y| row(&streamed, y).trim() == "Reply")
            .unwrap();
        assert!(row(&streamed, reply - 1).trim().is_empty());
        assert_eq!(row(&streamed, reply).trim_end(), " Reply");
        if mode == Mode::Viewer {
            assert!(row(&streamed, reply - 2).contains("tool output"));
        } else if mode == Mode::Fullscreen {
            assert!(row(&streamed, reply - 2).starts_with(" • Bash"));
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
            let [tool, blank] = &rows[rows.len() - 2..] else {
                unreachable!()
            };
            assert!(tool.contains('•') && tool.contains("Bash"), "{rows:?}");
            assert!(!blank.contains("Reply") && blank.is_ascii(), "{rows:?}");
            let (_, reply) = ansi.rsplit_once("\x1b[?25l\x1b[?7l\x1b[0m").unwrap();
            assert!(reply.contains("\x1b[?7h Reply\r\n"), "{reply:?}");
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
    app.ui.composer.insert("draft stays safe");
    app.open_menu(
        MenuScreen::Models(Default::default()),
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
    assert!(app.session.menu.is_some());

    // Paste routes to the filter query, never mutating the hidden composer.
    app.step(TermEvent::Paste("beta".into()), None).unwrap();
    assert_eq!(app.ui.composer.text(), "draft stays safe");
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    assert!(row(frame, 13).contains("Esc"));
    app.step(TermEvent::Key(Key::Enter), None).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Model {
            id: "beta/two".into(),
            owner: crate::ExpectedOwner::Native,
            options: crate::ModelOptions {
                fast: None,
                effort: crate::EffortChoice::Saved,
                save: crate::ModelSave::Remember
            }
        })
    );
    assert_eq!(app.ui.composer.text(), "draft stays safe");
}

#[test]
fn narrow_model_and_staged_pickers_keep_default_persistence_and_primary_shortcuts() {
    let exact = "openai-codex/gpt-6.3-astra · high";
    let exact_width = width(exact, 100) as u16 + 4; // margins and marker
    for (w, h) in [(40, 12), (40, 17), (exact_width, 17), (48, 17), (55, 17)] {
        let mut app = TuiApp::new(w, h);
        app.start_models("");
        let mut catalog = crate::ModelCatalog::from(vec![
            crate::PickerRow {
                id: "openai-codex/gpt-6.3-astra".into(),
                label: "openai-codex/gpt-6.3-astra".into(),
                available: true,
            },
            crate::PickerRow {
                id: "desktop/muse-glimmer-1.5-30b".into(),
                label: "desktop/muse-glimmer-1.5-30b".into(),
                available: true,
            },
        ]);
        catalog.facts.insert(
            "openai-codex/gpt-6.3-astra".into(),
            crate::ModelFacts {
                controls: Some(crate::ModelMeta {
                    default_effort: Some(ion_ai::Effort::High),
                    efforts: [
                        ion_ai::Effort::Off,
                        ion_ai::Effort::Low,
                        ion_ai::Effort::High,
                    ]
                    .into_iter()
                    .collect(),
                    default_fast: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        catalog.default_model = Some("openai-codex/gpt-6.3-astra".into());
        catalog.saved = catalog.default_model.iter().cloned().collect();
        let token = app.models_request().unwrap();
        app.session.menu.as_mut().unwrap().active =
            Some(Choice::Model("openai-codex/gpt-6.3-astra".into()));
        app.model_rows(&(), token, Ok(catalog), Some(Ok(())));

        let mut out = ShadowDiff::new(Vec::new());
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        let screen = (0..h).map(|y| row(frame, y)).collect::<Vec<_>>().join("\n");
        // Current + default model keeps both active checkmark and default indicator.
        assert!(screen.contains("› ✓★ gpt-"), "{w}x{h}:\n{screen}");
        let current = screen
            .lines()
            .find(|line| line.contains("› ✓★ gpt-"))
            .unwrap();
        let other = screen.lines().find(|line| line.contains("muse-")).unwrap();
        let column = |line: &str, name: &str| width(line.split_once(name).unwrap().0, w);
        assert_eq!(column(current, "gpt-"), column(other, "muse-"));
        assert_eq!(column(current, "openai"), column(other, "desktop"));
        // Keep one line even at 40x12.
        let layout = app.dock_layout();
        let hints = layout
            .footer
            .clone()
            .map(|y| row(frame, y))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(layout.footer.len(), 1);
        assert!(
            hints.contains("Enter select") && hints.contains("Esc"),
            "{w}x{h}: {hints}"
        );
        assert!(hints.contains("→ options"), "{w}x{h}: {hints}");
        assert!(
            !hints.contains("Ctrl+S") && !hints.contains("Ctrl+P"),
            "{hints}"
        );

        if w == 55 {
            assert!(hints.contains("Ctrl+F unfavorite"), "{hints}");
        }

        // Thinking advances to Speed; only the final confirmation persists the choice.
        app.step(TermEvent::Key(Key::Right), None).unwrap();
        app.render(Instant::now(), &mut out).unwrap();
        assert!(
            app.dock_layout()
                .footer
                .any(|y| row(out.shadow().unwrap(), y).contains("Enter next")),
            "{w}x{h}"
        );
        app.step(TermEvent::Key(Key::End), None).unwrap();
        app.render(Instant::now(), &mut out).unwrap();
        app.step(TermEvent::Key(Key::Enter), None).unwrap();
        app.render(Instant::now(), &mut out).unwrap();
        let frame = out.shadow().unwrap();
        let layout = app.dock_layout();
        if w == exact_width {
            let Body::Picker { description, .. } = layout.dock.unwrap().body else {
                panic!()
            };
            assert_eq!(description.len(), 1);
            assert_eq!(row(frame, description.start).trim(), exact);
        }
        let hints = layout
            .footer
            .clone()
            .map(|y| row(frame, y))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            hints.contains("Enter select")
                && hints.contains("Ctrl+S unpin")
                && hints.contains("Esc"),
            "{w}x{h}: {hints}"
        );
    }
}

#[test]
fn passive_recovery_notice_wraps_without_hiding_rerun_warning_or_queue_count() {
    let mut app = TuiApp::new(40, 17);
    app.activate(TurnId(1));
    app.session.passive = true;
    app.session.operator = true;
    app.queue_prompt("one".into(), true);
    app.queue_prompt("two".into(), true);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let screen = (0..17)
        .map(|y| row(&frame, y))
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(screen.contains("Command interrupted"), "{screen}");
    assert!(screen.contains("without rerunning it"), "{screen}");
    assert!(screen.contains("2 queued"), "{screen}");
}

#[test]
fn refused_operator_admission_never_claims_the_command_ran() {
    let mut app = TuiApp::new(42, 16);
    app.queue_shell("!pwd".into());
    assert!(matches!(app.next_action(), Some(crate::Action::Shell(_))));
    assert!(
        !app.activity_row(42)
            .unwrap()
            .text()
            .contains("Running Bash")
    );
    app.admission_failed();
    assert!(app.activity_row(42).is_none());
}

#[test]
fn running_draft_hints_follow_delivery_and_never_claim_a_provisional_call_ran() {
    let mut app = TuiApp::new(42, 16);
    let turn = TurnId(1);
    app.activate(turn);
    app.live(
        turn,
        ion_session::Seq(0),
        ion_session::LiveTail {
            active_tools: vec![ion_session::ActiveTool::new("bash")],
            ..Default::default()
        },
    );
    let rules = |app: &mut TuiApp| {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let dock = layout.dock.unwrap();
        (
            row(&frame, dock.top.unwrap()),
            row(&frame, dock.bottom.unwrap()),
        )
    };
    assert!(rules(&mut app).0.contains("Working"));
    for text in ["", "/settings", "!pwd", "line\\"] {
        app.ui.composer.take();
        app.ui.composer.insert(text);
        assert!(!rules(&mut app).1.contains("steer"), "{text}");
    }
    app.ui.composer.take();
    app.ui.composer.insert("also check discounts");
    assert!(
        rules(&mut app)
            .1
            .contains("Enter steer · Alt+Enter follow-up")
    );
    app.session.operator = true;
    let (top, bottom) = rules(&mut app);
    assert!(top.contains("Working"));
    assert!(bottom.contains("Alt+Enter follow-up") && !bottom.contains("steer"));
    app.request_stop();
    assert!(!rules(&mut app).1.contains("follow-up"));
}

#[test]
fn composer_rules_distinguish_shell_commands_from_prompts() {
    let mut app = TuiApp::new(80, 24);
    for expected in [crate::view::style::ACCENT, WARN] {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let dock = layout.dock.unwrap();
        for y in [dock.top.unwrap(), dock.bottom.unwrap()] {
            assert_eq!(frame.cells()[usize::from(y) * 80].style, expected);
        }
        app.ui.composer.insert("!pwd");
    }
}
