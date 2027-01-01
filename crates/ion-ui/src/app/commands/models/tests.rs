use super::*;
use crate::Key;

fn browser(menu: &Menu) -> &ModelBrowser {
    let MenuScreen::Models(browser) = &menu.screen else {
        panic!("expected models")
    };
    browser
}

fn rank(rows: &[PickerRow<Choice>], query: &str) -> Vec<PickerRow<Choice>> {
    rank_in(rows, rows, query)
}

fn row(id: &str) -> PickerRow<String> {
    PickerRow {
        id: id.into(),
        label: id.into(),
        available: true,
    }
}

#[test]
fn peer_badge_is_dim_and_search_prefers_exact_over_owner_and_offline_matches() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("");
    let mut catalog = crate::ModelCatalog::from(vec![row("antigravity/neon"), row("native/model")]);
    catalog.agents.insert("antigravity".into());
    catalog.saved.push("antigravity/neon".into());
    catalog.offline.push(PickerRow {
        available: false,
        ..row("native/gemini-4-neon")
    });
    app.model_rows(
        &(),
        app.models_request().unwrap(),
        Ok(catalog),
        Some(Ok(())),
    );
    let menu = app.session.menu.as_mut().unwrap();
    assert_eq!(menu.picker.rows()[0].label, "native/model");
    menu.paste("neon");
    assert_eq!(menu.picker.rows()[0].label, "antigravity/neon");
    let models = &browser(menu).models;
    assert_eq!(
        models.detail("antigravity/neon", false).as_deref(),
        Some("External ACP agent · peer tools")
    );
    assert!(models.detail("native/model", false).is_none());
    for w in [24, 36, 80] {
        let mut frame = crate::Frame::new(w, 2);
        crate::app::model_list::paint(&mut frame, menu, 0..2, true);
        let badge = frame.cells()[..usize::from(w)]
            .windows(3)
            .find(|cells| cells.iter().map(|c| c.ch).eq("ACP".chars()))
            .unwrap();
        assert!(
            badge
                .iter()
                .all(|cell| cell.style == crate::view::style::DIM)
        );
    }
}

#[test]
fn fuzzy_query_ranks_exact_prefix_substring_then_subsequence() {
    let rows = Choice::rows(
        [
            "local/q-w-e-n",
            "local/fast-qwen",
            "local/qwen4",
            "local/Qwen",
            "local/llama",
        ]
        .map(row)
        .to_vec(),
        Choice::Model,
    );
    let ranked = rank(&rows, "qwen");
    assert_eq!(
        ranked.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        [
            "local/Qwen",
            "local/qwen4",
            "local/fast-qwen",
            "local/q-w-e-n"
        ]
    );
    assert_eq!(rank(&rows, "l/qw").len(), 4);
}

#[test]
fn version_search_prefers_the_model_word_over_scattered_vendor_and_date_digits() {
    let opus = "bedrock/us.anthropic.claude-opus-5-5";
    let rows = Choice::rows(
        [
            "anthropic/claude-opus-4-5-20251101",
            "anthropic/claude-sonnet-5-5",
            opus,
        ]
        .map(row)
        .to_vec(),
        Choice::Model,
    );
    assert!(
        !rank(&rows, "opus55")
            .iter()
            .any(|r| r.label.contains("sonnet"))
    );
    for query in ["opus55", "opus5", "55opus", "bedrock/55OPUS:high"] {
        assert_eq!(
            rank(&rows, query).first().map(|r| r.label.as_str()),
            Some(opus),
            "{query}"
        );
    }
}

#[test]
fn version_search_checks_both_orders_even_when_the_first_matches() {
    let rows = Choice::rows(
        [
            "local/codex-long-52",
            "local/codex-preview-gpt-5.2-codex",
            "local/codex52",
        ]
        .map(row)
        .to_vec(),
        Choice::Model,
    );
    let ranked = rank(&rows, "codex52");
    assert_eq!(ranked[0].label, "local/codex52");
    assert_eq!(ranked[1].label, "local/codex-preview-gpt-5.2-codex");
}

#[test]
fn qualified_search_ranks_the_provider_before_a_proxy_with_the_same_id() {
    let rows = Choice::rows(
        [
            "proxy/openai/gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "local/astra",
        ]
        .map(row)
        .to_vec(),
        Choice::Model,
    );
    for query in [
        "openai/gpt-6.3-astra",
        "openai/gpt",
        "astra openai",
        " openai  astra ",
    ] {
        let ranked = rank(&rows, query);
        assert_eq!(
            ranked.len(),
            if query.contains('/') { 1 } else { 2 },
            "{query}"
        );
        assert_eq!(ranked[0].label, "openai/gpt-6.3-astra", "{query}");
    }
    assert_eq!(rank(&rows, "astra")[0].label, "local/astra");
}

#[test]
fn qualified_search_matches_the_suffix_only_against_the_model() {
    let rows = Choice::rows(
        ["local/alpha", "local/vendor/local-mini", "proxy/local"]
            .map(row)
            .to_vec(),
        Choice::Model,
    );
    for query in ["local/local", "LOCAL/loc", "local/local:high"] {
        let ranked = rank(&rows, query);
        assert_eq!(ranked.len(), 1, "{query}");
        assert_eq!(ranked[0].label, "local/vendor/local-mini");
    }
    assert_eq!(rank(&rows, "local/").len(), 2);
    assert!(rank(&rows, "local/localalpha").is_empty());
}

#[test]
fn case_distinct_routes_can_be_selected_by_their_full_id() {
    let rows = Choice::rows(["local/a", "local/A"].map(row).to_vec(), Choice::Model);
    for query in ["local/A", "local/a"] {
        assert_eq!(rank(&rows, query)[0].label, query);
    }
}

#[test]
fn selection_and_pinning_use_route_defaults_without_staging_options() {
    for (key, pinned) in [
        (Key::Enter, false),
        (Key::Ctrl('s'), false),
        (Key::Ctrl('s'), true),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert("draft");
        app.start_models("");
        let id = "lab/fast";
        let mut catalog = crate::ModelCatalog::from(vec![row(id)]);
        catalog.facts.insert(
            id.into(),
            crate::ModelFacts {
                controls: Some(crate::ModelMeta {
                    default_effort: Some(ion_ai::Effort::High),
                    fast: true,
                    default_fast: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        app.model_rows(
            &(),
            app.models_request().unwrap(),
            Ok(catalog),
            Some(Ok(())),
        );
        let MenuScreen::Models(browser) = &mut app.session.menu.as_mut().unwrap().screen else {
            panic!()
        };
        browser.default_model = pinned.then(|| Choice::Model(id.into()));
        app.render(
            std::time::Instant::now(),
            &mut crate::ShadowDiff::new(Vec::new()),
        )
        .unwrap();
        app.key(key);
        if key == Key::Enter {
            assert!(app.session.menu.is_none());
            assert_eq!(
                app.next_action(),
                Some(crate::Action::Model {
                    id: id.into(),
                    owner: crate::ExpectedOwner::Native,
                    options: crate::ModelOptions {
                        effort: crate::EffortChoice::Saved,
                        fast: None,
                        save: crate::ModelSave::Remember,
                    }
                })
            );
        } else {
            assert_eq!(
                app.next_action(),
                Some(crate::Action::SaveDefaultModel {
                    id: id.into(),
                    before: pinned.then(|| id.into()),
                })
            );
            app.model_pin_saved(id, !pinned);
            let menu = app.session.menu.as_ref().unwrap();
            assert_eq!(menu.model_default(), (!pinned).then_some(id));
            assert_eq!(menu.active, None);
            assert_eq!(app.next_action(), None);
        }
        assert_eq!(app.ui.composer.text(), "draft");
    }
}

#[test]
fn right_offers_the_only_explicit_level_of_a_variant_family() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("");
    let id = "lab/variant";
    let mut catalog = crate::ModelCatalog::from(vec![row(id)]);
    catalog.facts.insert(
        id.into(),
        crate::ModelFacts {
            controls: Some(crate::ModelMeta {
                efforts: [ion_ai::Effort::High].into_iter().collect(),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    app.model_rows(
        &(),
        app.models_request().unwrap(),
        Ok(catalog),
        Some(Ok(())),
    );
    let mut out = crate::ShadowDiff::new(Vec::new());
    for key in [Key::Right, Key::End, Key::Enter] {
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(key), None).unwrap();
    }
    assert!(matches!(
        app.next_action(),
        Some(crate::Action::Model {
            owner: crate::ExpectedOwner::Native,
            options: crate::ModelOptions {
                effort: crate::EffortChoice::Exact(Some(ion_ai::Effort::High)),
                ..
            },
            ..
        })
    ));
}

#[test]
fn enter_offers_unsaved_options_but_right_always_allows_overrides() {
    use ion_ai::Effort::{High, Low};
    for (default_effort, key, expected) in [
        (None, Key::Enter, "options"),
        (Some(Low), Key::Enter, "options"), // Saved but no longer supported.
        (Some(High), Key::Enter, "select"),
        (Some(High), Key::Right, "options"),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        let id = "lab/test";
        let mut catalog = crate::ModelCatalog::from(vec![row(id)]);
        let facts = catalog.facts.entry(id.into()).or_default();
        facts.controls = Some(crate::ModelMeta {
            default_effort,
            efforts: [High].into_iter().collect(),
            ..Default::default()
        });
        facts.controls.as_mut().unwrap().default_fast = Some(false);
        app.model_rows(
            &(),
            app.models_request().unwrap(),
            Ok(catalog),
            Some(Ok(())),
        );
        let mut out = crate::ShadowDiff::new(Vec::new());
        app.render(std::time::Instant::now(), &mut out).unwrap();
        assert_eq!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .shortcut(key, Default::default()),
            Some(expected)
        );
        app.key(key);
        if expected == "select" {
            assert!(app.session.menu.is_none());
            assert!(matches!(
                app.next_action(),
                Some(crate::Action::Model {
                    owner: crate::ExpectedOwner::Native,
                    options: crate::ModelOptions {
                        effort: crate::EffortChoice::Saved,
                        fast: None,
                        ..
                    },
                    ..
                })
            ));
            continue;
        }
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.key(Key::ShiftTab);
        assert!(matches!(
            app.session.menu.as_ref().unwrap().screen,
            MenuScreen::Thinking
        ));
        assert_eq!(app.next_action(), None);
        app.key(Key::Enter);
        assert!(matches!(
            app.session.menu.as_ref().unwrap().screen,
            MenuScreen::Speed
        ));
        assert_eq!(app.next_action(), None);
    }
}

#[test]
fn enter_stages_speed_alone_when_no_thinking_levels_are_available() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("");
    let mut catalog = crate::ModelCatalog::from(vec![row("lab/fast")]);
    catalog.facts.entry("lab/fast".into()).or_default().controls = Some(crate::ModelMeta {
        efforts: std::iter::empty().collect(),
        default_fast: Some(false),
        ..Default::default()
    });
    app.model_rows(
        &(),
        app.models_request().unwrap(),
        Ok(catalog),
        Some(Ok(())),
    );
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    app.key(Key::Enter);
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Speed
    ));
    assert_eq!(app.next_action(), None);
}

#[test]
fn staged_selection_keeps_the_draft_and_commits_only_on_final_confirmation() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("draft");
    app.start_models("");
    let token = app.models_request().unwrap();
    let mut catalog = crate::ModelCatalog::from(vec![row("a/local"), row("b/model")]);
    catalog.facts.insert(
        "b/model".into(),
        crate::ModelFacts {
            controls: Some(crate::ModelMeta {
                efforts: [ion_ai::Effort::Off, ion_ai::Effort::High]
                    .into_iter()
                    .collect(),
                default_fast: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
    let mut out = crate::ShadowDiff::new(Vec::new());
    for key in [
        Key::Right, // No options for a/local: don't select it.
        Key::Ctrl('p'),
        Key::End,
        Key::Enter,
        Key::Right,
        Key::End,
        Key::Enter,
        Key::Escape,
        Key::Enter,
        Key::Down,
    ] {
        app.render(std::time::Instant::now(), &mut out).unwrap();
        app.step(crate::TermEvent::Key(key), None).unwrap();
        assert_eq!(app.next_action(), None, "{key:?}");
    }
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::Model {
            id: "b/model".into(),
            owner: crate::ExpectedOwner::Native,
            options: crate::ModelOptions {
                effort: crate::EffortChoice::Exact(Some(ion_ai::Effort::High)),
                save: crate::ModelSave::Remember,
                fast: Some(true)
            }
        })
    );
    assert_eq!(app.ui.composer.text(), "draft");
}

#[test]
fn enter_while_loading_does_not_select_a_model_that_arrives_later() {
    let mut app = TuiApp::new(80, 24);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.start_models("");
    let token = app.models_request().unwrap();
    let mut keys = "alpha"
        .chars()
        .map(Key::Char)
        .chain([Key::Enter])
        .map(crate::TermEvent::Key)
        .collect();
    assert!(!app.pump_input(&mut keys, &out).unwrap());
    assert!(keys.is_empty());
    let rows = vec![row("local/alpha"), row("other/alpha")];
    app.model_rows(&(), token, Ok(rows.into()), None);
    app.render(std::time::Instant::now(), &mut out).unwrap();
    assert!(!app.pump_input(&mut keys, &out).unwrap());
    assert_eq!(app.next_action(), None);
    assert_eq!(app.session.menu.as_ref().unwrap().query, "alpha");
    app.key(Key::Enter);
    assert!(
        matches!(app.next_action(), Some(crate::Action::Model { id, .. }) if id == "local/alpha")
    );
}

#[test]
fn confirmation_preserves_effort_but_refresh_can_reveal_a_literal_id() {
    for literal in [false, true] {
        let mut app = TuiApp::new(80, 24);
        app.start_models("same:low");
        let token = app.models_request().unwrap();
        let mut rows = vec![row("local/same"), row("peer/same")];
        app.model_rows(&(), token, Ok(rows.clone().into()), None);
        if literal {
            rows.push(row("local/same:low"));
        }
        app.model_rows(&(), token, Ok(rows.into()), Some(Ok(())));
        app.render(
            std::time::Instant::now(),
            &mut crate::ShadowDiff::new(Vec::new()),
        )
        .unwrap();
        app.key(Key::Enter);
        assert_eq!(
            app.next_action(),
            Some(crate::Action::Model {
                id: if literal {
                    "local/same:low"
                } else {
                    "local/same"
                }
                .into(),
                owner: crate::ExpectedOwner::Native,
                options: crate::ModelOptions {
                    fast: None,
                    effort: crate::EffortChoice::from_override(
                        (!literal).then_some(ion_ai::Effort::Low)
                    ),
                    save: crate::ModelSave::Remember,
                }
            })
        );
    }
}

#[test]
fn initial_query_prefers_the_best_match_over_the_active_model() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("qwen");
    app.session.menu.as_mut().unwrap().active = Some(Choice::Model("local/qwen-long".into()));
    let token = app.models_request().unwrap();
    app.model_rows(
        &(),
        token,
        Ok(["local/qwen-long", "local/qwen4"].map(row).to_vec().into()),
        Some(Ok(())),
    );
    assert_eq!(
        app.session.menu.unwrap().picker.selected().unwrap().label,
        "local/qwen4"
    );
}

struct ScopedHost;

fn scoped(rows: Vec<PickerRow<String>>) -> crate::ModelCatalog {
    crate::ModelCatalog {
        rows,
        saved: vec!["local/c".into(), "local/a".into()],
        default_model: Some("local/b".into()),
        ..Default::default()
    }
}

impl crate::TuiHost for ScopedHost {
    async fn models(&self) -> Result<crate::ModelCatalog, String> {
        Ok(scoped(
            [
                ("local/a", true),
                ("local/b", true),
                ("local/c", true),
                ("local/off", false),
            ]
            .map(|(id, available)| PickerRow {
                id: id.into(),
                label: id.into(),
                available,
            })
            .to_vec(),
        ))
    }
}

#[tokio::test]
async fn narrow_scoped_rows_mark_unavailable_models_before_the_name() {
    let mut app = TuiApp::new(48, 20);
    app.scoped_models(&ScopedHost).await.unwrap();
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    let unavailable = out
        .shadow()
        .unwrap()
        .cells()
        .chunks(48)
        .map(|cells| cells.iter().map(|c| c.ch).collect::<String>())
        .find(|line| line.contains("off") && line.contains("local"))
        .unwrap();
    assert!(
        unavailable.split_once("off").unwrap().0.contains('!'),
        "{unavailable}"
    );
}

#[tokio::test]
async fn filtered_scope_reorders_only_visible_enabled_neighbors() {
    struct Host;
    impl crate::TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let ids = ["p/one", "hidden/two", "p/three"];
            Ok(crate::ModelCatalog {
                rows: ids.map(row).to_vec(),
                saved: ids.map(String::from).to_vec(),
                ..Default::default()
            })
        }
    }
    let mut app = TuiApp::new(48, 20);
    app.scoped_models(&Host).await.unwrap();
    app.session.menu.as_mut().unwrap().paste("p/");
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(crate::TermEvent::Key(Key::AltDown), None).unwrap();
    assert_eq!(
        app.session.model_scope.as_deref().unwrap(),
        ["p/three", "hidden/two", "p/one"]
    );
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::AltUp);
    assert_eq!(
        app.session.model_scope.as_deref().unwrap(),
        ["p/one", "hidden/two", "p/three"]
    );
}

#[tokio::test]
async fn scoped_space_requires_paint_and_only_toggles_outside_search() {
    let mut app = TuiApp::new(100, 40);
    app.scoped_models(&ScopedHost).await.unwrap();
    let space = Key::Char(' ');
    app.key(space);
    assert!(app.session.model_scope.is_none());
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(crate::TermEvent::Repeat(space), None).unwrap();
    assert!(app.session.model_scope.is_none());
    app.key(space);
    assert_eq!(app.session.model_scope.as_deref().unwrap(), ["local/a"]);
    let menu = app.session.menu.as_ref().unwrap();
    assert!(menu.query.is_empty());
    assert_eq!(
        menu.picker.selected().unwrap().id,
        Choice::Model("local/c".into())
    );

    app.session.menu.as_mut().unwrap().paste("local");
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(space);
    app.key(Key::Char('a'));
    assert_eq!(app.session.menu.as_ref().unwrap().query, "local a");
    assert_eq!(app.session.model_scope.as_deref().unwrap(), ["local/a"]);
    assert_eq!(app.next_action(), None);
}

#[tokio::test]
async fn scoped_edits_wait_for_paint_but_saving_does_not_need_a_match() {
    use crate::{Action, TermEvent};
    let mut app = TuiApp::new(80, 24);
    app.scoped_models(&ScopedHost).await.unwrap();
    let all = TermEvent::Key(Key::Ctrl('a'));
    let mut input = [TermEvent::Paste("local/b".into()), all.clone()].into();
    app.input(&mut input).unwrap();
    assert_eq!(input.front(), Some(&all));
    app.input(&mut input).unwrap();
    assert!(app.session.model_scope.is_none());

    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(all, None).unwrap();
    assert_eq!(
        app.session.model_scope.as_deref().unwrap(),
        ["local/c", "local/a", "local/b"]
    );

    let save = TermEvent::Key(Key::Ctrl('s'));
    let mut input = [TermEvent::Paste("-missing".into()), save.clone()].into();
    app.input(&mut input).unwrap();
    assert_eq!(input.front(), Some(&save));
    assert!(app.session.menu.as_ref().unwrap().picker.is_empty());
    app.input(&mut input).unwrap();
    assert_eq!(app.next_action(), None);
    // Saving does not need a selected row, but the filter must be visible.
    app.step(TermEvent::Resize(80, 2), None).unwrap();
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(save.clone(), None).unwrap();
    assert_eq!(app.next_action(), None);
    app.step(TermEvent::Resize(80, 24), None).unwrap();
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(save, None).unwrap();
    assert!(
        matches!(app.next_action(), Some(Action::SaveModels { models, .. })
        if models == ["local/c", "local/a", "local/b"])
    );
}

#[test]
fn discovery_prefers_active_over_default_unless_the_user_moved() {
    for moved in [false, true] {
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        app.session.menu.as_mut().unwrap().active = Some(Choice::Model("local/c".into()));
        let token = app.models_request().unwrap();
        let mut cached = vec![row("local/a"), row("local/b")];
        app.model_rows(&ScopedHost, token, Ok(scoped(cached.clone())), None);
        assert_eq!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .unwrap()
                .label,
            "local/b"
        );
        if moved {
            app.key(Key::Up);
        }
        cached.push(row("local/c"));
        app.model_rows(&ScopedHost, token, Ok(scoped(cached)), Some(Ok(())));
        assert_eq!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .unwrap()
                .label,
            if moved { "local/a" } else { "local/c" }
        );
    }
}

#[tokio::test]
async fn favorites_lead_in_cycle_order_and_search_is_not_scoped() {
    let mut app = TuiApp::new(80, 24);
    app.ui.composer.insert("draft");
    app.start_models("");
    app.session.menu.as_mut().unwrap().active = Some(Choice::Model("local/a".into()));
    let token = app.models_request().unwrap();
    app.load_models(token, &ScopedHost, Some(Ok(()))).await;
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.title(), "Model (2/4)");
    assert_eq!(
        menu.picker
            .rows()
            .iter()
            .map(|r| r.label.as_str())
            .collect::<Vec<_>>(),
        ["local/c", "local/a", "local/b", "local/off"]
    );
    app.key(Key::Char('b'));
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label,
        "local/b"
    );
    app.key(Key::Ctrl('u'));
    assert_eq!(app.session.menu.as_ref().unwrap().title(), "Model (2/4)");
    assert_eq!(app.ui.composer.text(), "draft");
}

#[tokio::test]
async fn unavailable_favorites_do_not_steal_focus_or_promote_offline_models() {
    struct Offline;
    impl crate::TuiHost for Offline {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let mut catalog =
                crate::ModelCatalog::from(vec![row("local/ready"), row("local/ready")]);
            catalog.offline.push(PickerRow {
                available: false,
                ..row("local/off")
            });
            catalog.saved = vec!["local/missing".into(), "local/off".into()];
            Ok(catalog)
        }

        fn cycle_order(
            &self,
            _: Vec<PickerRow<String>>,
            patterns: &[String],
        ) -> Vec<PickerRow<String>> {
            // The CLI emits unavailable placeholders for unresolved choices.
            patterns
                .iter()
                .map(|id| PickerRow {
                    available: false,
                    ..row(id)
                })
                .collect()
        }
    }
    let mut app = TuiApp::new(80, 24);
    app.session.snapshot.settings = Some(ion_agent::SessionSettings {
        model: ion_ai::ModelRef {
            provider: ion_ai::ProviderId("local".into()),
            model: ion_ai::ModelId("off".into()),
        },
        effort: None,
        cwd: "/project".into(),
        context_window: None,
        context_tokens: None,
        auto_compact: true,
        model_available: false,
        peer_id: None,
        quota: None,
        compaction_model: None,
        compaction_available: true,
    });
    app.start_models("");
    let token = app.models_request().unwrap();
    app.load_models(token, &Offline, Some(Ok(()))).await;
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.picker.len(), 1);
    assert_eq!(menu.picker.selected().unwrap().label, "local/ready");
    app.session.menu.as_mut().unwrap().paste("missing");
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 0);
    app.session.menu.as_mut().unwrap().query.clear();
    app.session.menu.as_mut().unwrap().paste("off");
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.picker.len(), 1);
    assert_eq!(menu.picker.selected().unwrap().label, "local/off");
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    app.key(Key::Enter);
    app.key(Key::Ctrl('s'));
    assert_eq!(app.next_action(), None);
    app.key(Key::Ctrl('f'));
    assert!(
        matches!(app.next_action(), Some(crate::Action::SaveModels {models, ..}) if models == ["local/missing"])
    );
}

#[test]
fn provider_list_can_change_or_clear_a_filter_even_with_no_matches() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("beta");
    let token = app.models_request().unwrap();
    app.model_rows(
        &(),
        token,
        Ok(vec![row("peer/beta"), row("lab/alpha")].into()),
        Some(Ok(())),
    );
    for (provider, count) in [(Some("lab"), 0), (Some("peer"), 1), (None, 1)] {
        choose_provider(&mut app, provider.unwrap_or("All providers"));
        let menu = app.session.menu.as_ref().unwrap();
        assert!(matches!(menu.screen, MenuScreen::Models(_)));
        assert_eq!(browser(menu).filter.as_deref(), provider);
        assert_eq!(menu.query, "beta");
        assert_eq!(menu.picker.len(), count);
    }
}

#[tokio::test]
async fn moving_a_favorite_skips_missing_ids_and_follows_the_saved_row() {
    struct Host(Vec<String>);
    impl crate::TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            Ok(crate::ModelCatalog {
                rows: ["lab/a", "lab/b", "lab/c"].map(row).to_vec(),
                saved: self.0.clone(),
                ..Default::default()
            })
        }
        fn cycle_order(
            &self,
            _: Vec<PickerRow<String>>,
            patterns: &[String],
        ) -> Vec<PickerRow<String>> {
            patterns
                .iter()
                .map(|id| PickerRow {
                    available: id != "lab/missing",
                    ..row(id)
                })
                .collect()
        }
    }
    let mut host = Host(vec![
        "lab/a".into(),
        "lab/missing".into(),
        "lab/b".into(),
        "lab/c".into(),
    ]);
    let mut app = TuiApp::new(100, 24);
    app.start_models("");
    let token = app.models_request().unwrap();
    app.load_models(token, &host, None).await;
    app.key(Key::AltDown);
    assert_eq!(app.next_action(), None);
    for (key, expected, position) in [
        (Key::AltDown, ["lab/b", "lab/missing", "lab/a", "lab/c"], 2),
        (Key::AltUp, ["lab/a", "lab/missing", "lab/b", "lab/c"], 1),
    ] {
        app.render(
            std::time::Instant::now(),
            &mut crate::ShadowDiff::new(Vec::new()),
        )
        .unwrap();
        app.key(key);
        let Some(crate::Action::SaveModels { before, models }) = app.next_action() else {
            panic!("expected save for {key:?}")
        };
        assert_eq!(before, host.0);
        assert_eq!(models, expected);
        host.0 = models.clone();
        app.scope_saved(&host, models).await;
        let picker = &app.session.menu.as_ref().unwrap().picker;
        assert_eq!(picker.selected().unwrap().label, "lab/a");
        assert_eq!(picker.position(), Some((position, 3)));
        assert_eq!(app.models_request(), Some(token));
    }
    app.load_models(token, &host, Some(Ok(()))).await;
    assert_eq!(app.models_request(), None);
    assert_eq!(
        app.session.menu.unwrap().picker.selected().unwrap().label,
        "lab/a"
    );
}

#[tokio::test]
async fn favorite_moves_ignore_boundaries_and_non_favorites() {
    for (id, key) in [
        ("local/c", Key::AltUp),
        ("local/a", Key::AltDown),
        ("local/b", Key::AltUp),
        ("local/b", Key::AltDown),
    ] {
        let mut app = TuiApp::new(80, 24);
        app.start_models("");
        app.session.menu.as_mut().unwrap().active = Some(Choice::Model(id.into()));
        let token = app.models_request().unwrap();
        app.load_models(token, &ScopedHost, Some(Ok(()))).await;
        app.render(
            std::time::Instant::now(),
            &mut crate::ShadowDiff::new(Vec::new()),
        )
        .unwrap();
        app.key(key);
        assert_eq!(app.next_action(), None);
        let menu = app.session.menu.as_ref().unwrap();
        assert_eq!(menu.picker.selected().unwrap().label, id);
        assert_eq!(menu.warning, None);
    }
}

#[tokio::test]
async fn toggling_a_favorite_follows_the_row_through_filtered_reordering() {
    struct Host(Vec<String>);
    impl crate::TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            Ok(crate::ModelCatalog {
                rows: ["lab/a", "lab/b", "peer/b"].map(row).to_vec(),
                saved: self.0.clone(),
                ..Default::default()
            })
        }
    }
    let mut app = TuiApp::new(80, 24);
    app.start_models("lab");
    let token = app.models_request().unwrap();
    let mut host = Host(vec!["lab/missing".into()]);
    app.load_models(token, &host, None).await;
    choose_provider(&mut app, "lab");
    app.step(crate::TermEvent::Key(Key::End), None).unwrap();
    for position in [1, 2] {
        app.render(
            std::time::Instant::now(),
            &mut crate::ShadowDiff::new(Vec::new()),
        )
        .unwrap();
        app.key(Key::Ctrl('f'));
        let Some(crate::Action::SaveModels { before, models }) = app.next_action() else {
            panic!()
        };
        assert_eq!(before, host.0);
        assert_eq!(models[0], "lab/missing");
        assert_eq!(models.contains(&"lab/b".to_owned()), position == 1);
        host.0 = models.clone();
        app.scope_saved(&host, models).await;
        let menu = app.session.menu.as_ref().unwrap();
        assert_eq!(browser(menu).filter.as_deref(), Some("lab"));
        assert_eq!(menu.query, "lab");
        assert_eq!(menu.picker.selected().unwrap().label, "lab/b");
        assert_eq!(menu.picker.position(), Some((position, 2)));
    }
}

#[tokio::test]
async fn browsing_agent_models_preserves_management_and_opens_providers_on_ctrl_l() {
    struct Host;
    impl crate::TuiHost for Host {
        async fn models(&self) -> Result<crate::ModelCatalog, String> {
            let mut catalog = crate::ModelCatalog::from(vec![row("lab/one")]);
            catalog.agents.insert("lab".into());
            Ok(catalog)
        }
        fn agent_options(
            &self,
        ) -> Result<std::collections::BTreeMap<String, crate::AgentOption>, String> {
            Ok([(
                "lab".into(),
                crate::AgentOption {
                    owner: "peer".into(),
                    configuration: [0; 32],
                },
            )]
            .into())
        }
        fn providers(&self) -> Result<Vec<crate::ProviderInfo>, String> {
            Ok(vec![crate::ProviderInfo {
                id: "native".into(),
                access: crate::ProviderAccess::NoKey,
                saved: false,
            }])
        }
    }
    let mut app = TuiApp::new(80, 24);
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.providers(&Host, None);
    app.session.menu.as_mut().unwrap().paste("external");
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    assert_eq!(app.next_action(), Some(crate::Action::Agents));
    app.agents(&Host).unwrap();
    app.key(Key::Escape);
    let providers = app.session.menu.as_ref().unwrap();
    assert_eq!(providers.query, "external");
    assert_eq!(providers.available_choice(), Some(&Choice::Agents));
    app.key(Key::Ctrl('c'));
    app.agents(&Host).unwrap();
    app.key(Key::Down);
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Right);
    app.key(Key::Down);
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    app.load_models(app.models_request().unwrap(), &Host, Some(Ok(())))
        .await;
    app.key(Key::Ctrl('l'));
    let Some(crate::Action::Providers(preferred)) = app.next_action() else {
        panic!()
    };
    app.providers(&Host, preferred);
    for expected in ["Model", "ACP · lab", "Agent"] {
        app.key(Key::Escape);
        let menu = app.session.menu.as_ref().unwrap();
        assert!(menu.title().starts_with(expected), "{}", menu.title());
        assert!(menu.picker.painted_selection().is_none());
    }
}

#[test]
fn browsing_a_provider_does_not_lock_the_query_to_its_namespace() {
    struct Host;
    impl crate::TuiHost for Host {
        fn providers(&self) -> Result<Vec<crate::ProviderInfo>, String> {
            Ok(["lab", "peer"]
                .map(|id| crate::ProviderInfo {
                    id: id.into(),
                    access: crate::ProviderAccess::NoKey,
                    saved: false,
                })
                .to_vec())
        }
    }
    let mut app = TuiApp::new(80, 24);
    app.providers(&Host, None);
    let mut out = crate::ShadowDiff::new(Vec::new());
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Providers
    ));
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Manage(_)
    ));
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    let rows = vec![row("lab/alpha"), row("peer/beta")];
    app.model_rows(
        &(),
        app.models_request().unwrap(),
        Ok(rows.into()),
        Some(Ok(())),
    );
    let menu = app.session.menu.as_ref().unwrap();
    assert!(menu.query.is_empty());
    assert_eq!(browser(menu).filter.as_deref(), Some("lab"));
    assert_eq!(menu.picker.len(), 1);
    choose_provider(&mut app, "peer");
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.picker.len(), 1);
    assert_eq!(menu.picker.selected().unwrap().label, "peer/beta");
    app.step(crate::TermEvent::Key(Key::Escape), None).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Manage(_)
    ));
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    app.key(Key::Ctrl('l'));
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Providers
    ));
    assert_eq!(app.next_action(), None);
}

#[test]
fn switching_provider_strips_only_a_known_prefix_and_keeps_effort() {
    for query in ["LAB/vendor/beta:low", "vendor/beta:low"] {
        let mut app = TuiApp::new(80, 24);
        app.start_models(query);
        let rows = vec![row("lab/vendor/beta"), row("peer/vendor/beta")];
        app.model_rows(
            &(),
            app.models_request().unwrap(),
            Ok(rows.into()),
            Some(Ok(())),
        );
        choose_provider(&mut app, "peer");
        let menu = app.session.menu.as_ref().unwrap();
        assert_eq!(menu.query, "vendor/beta:low");
        assert_eq!(menu.picker.selected().unwrap().label, "peer/vendor/beta");
    }
}

#[test]
fn provider_load_errors_are_visible_in_the_model_picker() {
    struct Host;
    impl crate::TuiHost for Host {
        fn providers(&self) -> Result<Vec<crate::ProviderInfo>, String> {
            Err("invalid provider config".into())
        }
    }
    let mut app = TuiApp::new(80, 24);
    app.session.warning = Some("conversation warning".into());
    app.key(Key::Ctrl('l'));
    app.key(Key::Ctrl('l'));
    let Some(crate::Action::Providers(preferred)) = app.next_action() else {
        panic!()
    };
    app.providers(&Host, preferred);
    // Cached model discovery may finish before the next paint.
    app.model_rows(
        &(),
        app.models_request().unwrap(),
        Ok(vec![row("lab/one")].into()),
        None,
    );
    let layout = app.dock_layout();
    let screen: String = app
        .frame(&layout)
        .cells()
        .iter()
        .map(|cell| cell.ch)
        .collect();
    assert!(screen.contains("invalid provider config"), "{screen}");
    assert_eq!(app.session.warning.as_deref(), Some("conversation warning"));
}

#[test]
fn provider_menu_preserves_search_and_requires_confirmation() {
    let mut app = TuiApp::new(45, 14);
    app.ui.composer.insert("draft");
    app.start_models("beta");
    let token = app.models_request().unwrap();
    app.model_rows(
        &(),
        token,
        Ok(vec![row("lab/beta"), row("peer/beta")].into()),
        Some(Ok(())),
    );
    choose_provider(&mut app, "peer");
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "beta");
    assert_eq!(menu.picker.len(), 1);
    assert_eq!(menu.picker.selected().unwrap().label, "peer/beta");
    choose_provider(&mut app, "All providers");
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 2);
    assert_eq!(app.ui.composer.text(), "draft");
    assert_eq!(app.next_action(), None);
}

fn choose_provider(app: &mut TuiApp, name: &str) {
    app.key(Key::Tab);
    app.session.menu.as_mut().unwrap().paste(name);
    app.key(Key::Enter);
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::ModelProvider
    ));
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Models(_)
    ));
}

#[test]
fn failed_refresh_revokes_painted_models_until_retry() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("one");
    let token = app.models_request().unwrap();
    app.model_rows(&(), token, Ok(vec![row("lab/one")].into()), None);
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    assert!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .painted_selection()
            .is_some()
    );
    app.model_rows(&(), token, Err("catalog unavailable".into()), Some(Ok(())));
    app.key(Key::Enter);
    assert!(app.next_action().is_none());
    assert!(app.models_request().is_none());
    app.key(Key::Ctrl('l'));
    assert!(matches!(
        app.next_action(),
        Some(crate::Action::Providers(_))
    ));
    app.key(Key::Ctrl('r'));
    assert!(app.models_request().is_some());
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "one");
    assert!(menu.warning.is_none());
}

#[test]
fn refresh_drops_only_a_vanished_provider_filter() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("beta");
    let token = app.models_request().unwrap();
    let load = |app: &mut TuiApp, ids: &[&str], refresh| {
        let rows = ids.iter().copied().map(row).collect::<Vec<_>>();
        app.model_rows(&(), token, Ok(rows.into()), refresh);
    };
    load(&mut app, &["lab/alpha", "peer/beta"], None);
    choose_provider(&mut app, "lab");
    load(&mut app, &["lab/other", "peer/beta"], None);
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(browser(menu).filter.as_deref(), Some("lab"));
    assert_eq!(menu.picker.len(), 0);
    load(&mut app, &["peer/beta", "peer/other"], Some(Ok(())));
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(browser(menu).filter, None);
    assert_eq!(menu.query, "beta");
    assert_eq!(menu.picker.selected().unwrap().label, "peer/beta");
}

#[test]
fn refresh_keeps_the_highlight_but_typing_selects_the_best_match() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("qw");
    let token = app.models_request().unwrap();
    app.model_rows(
        &(),
        token,
        Ok(["local/qwen-a", "local/qwen-b"].map(row).to_vec().into()),
        None,
    );
    app.key(Key::Down);
    app.model_rows(
        &(),
        token,
        Ok(["local/qwen-b", "local/qw"].map(row).to_vec().into()),
        Some(Ok(())),
    );
    let select = |app: &TuiApp| {
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label
            .clone()
    };
    assert_eq!(select(&app), "local/qwen-b");
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 2);
    app.key(Key::Char('e'));
    assert_eq!(select(&app), "local/qwen-b");
    app.key(Key::Escape);
    app.start_models("");
    app.model_rows(
        &(),
        token,
        Ok(vec![row("late")].into()),
        Some(Err("late warning".into())),
    );
    assert!(app.session.menu.as_ref().unwrap().warning.is_none());
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 0);
}

#[test]
fn returning_from_staged_picker_requires_repaint_before_confirming() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("");
    let token = app.models_request().unwrap();
    let mut catalog = crate::ModelCatalog::from(vec![row("b/model")]);
    catalog.facts.insert(
        "b/model".into(),
        crate::ModelFacts {
            controls: Some(crate::ModelMeta {
                efforts: [ion_ai::Effort::Off, ion_ai::Effort::High]
                    .into_iter()
                    .collect(),
                default_fast: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(crate::TermEvent::Key(Key::Right), None).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Thinking
    ));
    app.render(std::time::Instant::now(), &mut out).unwrap();

    let thinking = app.session.menu.as_ref().unwrap();
    assert!(thinking.active.is_none());
    assert_eq!(thinking.picker.selected().unwrap().label, "default");

    // Returning to Model stays on Surface::Picker; it must still wait for a fresh paint.
    app.step(crate::TermEvent::Key(Key::Escape), None).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Models(_)
    ));
    app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Models(_)
    ));
    app.step(crate::TermEvent::Key(Key::Ctrl('s')), None)
        .unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Models(_)
    ));

    app.step(crate::TermEvent::Key(Key::Right), None).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Models(_)
    ));
    // Once painted and acknowledged, confirmation advances normally.
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(crate::TermEvent::Key(Key::Right), None).unwrap();
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Thinking
    ));
}

#[test]
fn cancelling_provider_selection_keeps_highlight_and_clearing_search_keeps_provider() {
    let mut app = TuiApp::new(80, 24);
    app.start_models("");
    let token = app.models_request().unwrap();
    let mut catalog = crate::ModelCatalog::from(vec![row("local/a"), row("local/b")]);
    catalog.offline.push(PickerRow {
        id: "offline/m1".into(),
        label: "offline/m1".into(),
        available: false,
    });
    app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
    app.key(Key::Down);
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .label,
        "local/b"
    );
    app.key(Key::ShiftTab);
    assert!(matches!(
        app.session.menu.as_ref().unwrap().screen,
        MenuScreen::Models(_)
    ));
    for key in [Key::Tab, Key::Ctrl('p'), Key::Escape] {
        app.key(if key == Key::Escape { Key::Tab } else { key });
        assert!(matches!(
            app.session.menu.as_ref().unwrap().screen,
            MenuScreen::ModelProvider
        ));
        app.session.menu.as_mut().unwrap().paste("offline");
        if key == Key::Escape {
            app.key(key);
            let menu = app.session.menu.as_ref().unwrap();
            assert!(matches!(menu.screen, MenuScreen::ModelProvider));
            assert!(menu.query.is_empty());
        }
        app.key(key);
        assert!(matches!(
            app.session.menu.as_ref().unwrap().screen,
            MenuScreen::Models(_)
        ));
        assert_eq!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .unwrap()
                .label,
            "local/b",
            "{key:?}"
        );
    }

    app.session.menu.as_mut().unwrap().paste("m1");
    choose_provider(&mut app, "offline");
    assert_eq!(
        browser(app.session.menu.as_ref().unwrap())
            .filter
            .as_deref(),
        Some("offline")
    );
    // Only clearing the provider filter returns to ready-only browsing.
    app.key(Key::Ctrl('u'));
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(browser(menu).filter.as_deref(), Some("offline"));
    assert_eq!(menu.picker.selected().unwrap().label, "offline/m1");
    choose_provider(&mut app, "All providers");
    assert_eq!(app.session.menu.as_ref().unwrap().picker.len(), 2);
}

#[test]
fn staged_thinking_and_speed_show_route_default_effort_and_accurate_save_state() {
    let mut app = TuiApp::new(40, 17);
    app.session.snapshot.settings = Some(ion_agent::SessionSettings {
        model: ion_ai::ModelRef {
            provider: ion_ai::ProviderId("openai-codex".into()),
            model: ion_ai::ModelId("gpt-6.3-astra".into()),
        },
        effort: None,
        cwd: "/project".into(),
        context_window: None,
        context_tokens: None,
        auto_compact: true,
        model_available: true,
        peer_id: None,
        quota: None,
        compaction_model: None,
        compaction_available: true,
    });
    app.session.snapshot.meta.fast = true;
    app.start_models("");
    let token = app.models_request().unwrap();
    let mut catalog = crate::ModelCatalog::from(vec![row("openai-codex/gpt-6.3-astra")]);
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
    app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
    let mut out = crate::ShadowDiff::new(Vec::new());
    app.render(std::time::Instant::now(), &mut out).unwrap();

    // Right opens options without committing to a pin.
    app.step(crate::TermEvent::Key(Key::Right), None).unwrap();
    let thinking = app.session.menu.as_ref().unwrap();
    assert!(matches!(thinking.screen, MenuScreen::Thinking));
    assert_eq!(thinking.picker.rows()[3].label, "high  default");
    let selected = thinking.picker.selected().unwrap();
    assert_eq!(selected.label, "provider default");
    assert_eq!(thinking.active.as_ref(), Some(&selected.id));

    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Enter);
    let speed = app.session.menu.as_ref().unwrap();
    assert!(matches!(speed.screen, MenuScreen::Speed));
    let selected = speed.picker.selected().unwrap();
    assert_eq!(speed.active.as_ref(), Some(&selected.id));
    assert!(selected.label.starts_with("fast "));
    assert_eq!(speed.picker.rows()[0].label.find("normal usage"), Some(10));
    assert_eq!(selected.label.find("increased usage"), Some(10));
    let detail = speed.staged().unwrap().detail(&speed.screen, 36);
    assert!(detail.contains("provider default"), "{detail}");
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.key(Key::Ctrl('s'));
    assert!(matches!(
        app.next_action(),
        Some(crate::Action::SaveDefaultModel { .. })
    ));
    assert!(!detail.contains("effort"), "{detail}");

    // Back restores the staged thinking choice.
    app.step(crate::TermEvent::Key(Key::Escape), None).unwrap();
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(crate::TermEvent::Key(Key::Down), None).unwrap();
    app.step(crate::TermEvent::Key(Key::Down), None).unwrap();
    app.render(std::time::Instant::now(), &mut out).unwrap();
    app.step(crate::TermEvent::Key(Key::Enter), None).unwrap();
    let detail = app
        .session
        .menu
        .as_ref()
        .unwrap()
        .staged()
        .unwrap()
        .detail(&MenuScreen::Speed, 36);
    assert!(detail.contains("low"), "{detail}");
    assert!(!detail.contains("pin default"), "{detail}");
}

#[tokio::test]
async fn model_rows_align_context_and_badges_even_when_some_facts_are_missing() {
    use crate::view::style::DIM;
    let mut catalog = crate::TuiHost::models(&ScopedHost).await.unwrap();
    catalog.rows.push(PickerRow {
        available: false,
        ..row("local/clash")
    });
    catalog.rows.push(row("local/plain"));
    catalog.rows.push(row("agent/neon"));
    catalog.agents.insert("agent".into());
    catalog
        .facts
        .entry("local/clash".into())
        .or_default()
        .connection_conflict = true;
    let mut app = TuiApp::new(100, 40);
    app.start_models("");
    app.session.menu.as_mut().unwrap().active = Some(Choice::Model("local/c".into()));
    let token = app.models_request().unwrap();
    // Discovery adds context windows without changing the rows or their order.
    let mut initial = scoped(catalog.rows.clone());
    initial.agents.clone_from(&catalog.agents);
    app.model_rows(&ScopedHost, token, Ok(initial), None);
    for (id, n) in [
        ("local/c", 400_000),
        ("local/b", 1_000_000),
        ("local/plain", 64_000),
        ("agent/neon", 128_000),
    ] {
        catalog.facts.entry(id.into()).or_default().context = Some(n);
    }
    app.model_rows(&ScopedHost, token, Ok(catalog), Some(Ok(())));
    let menu = app.session.menu.as_mut().unwrap();
    for w in [22, 32, 42, 48, 60, 80, 100] {
        let mut frame = crate::Frame::new(w, 7);
        crate::app::model_list::paint(&mut frame, menu, 0..7, true);
        let rows: Vec<_> = frame.cells().chunks(usize::from(w)).collect();
        let lines: Vec<String> = rows
            .iter()
            .map(|r| r.iter().map(|c| c.ch).collect())
            .collect();
        let column = |line: &str, text: &str| line.split_once(text).unwrap().0.chars().count();
        assert!(lines[0].contains("› ✓• c "), "{lines:?}");
        let provider = column(&lines[0], "local");
        let badge = column(&lines[0], "•");
        for (i, line) in lines.iter().enumerate() {
            assert!(!line.contains('♥'));
            let id = &menu.picker.rows()[i].label;
            let (owner, name) = id.split_once('/').unwrap();
            assert_eq!(column(line, owner), provider, "{lines:?}");
            assert!(
                line.chars()
                    .skip(badge + 2)
                    .collect::<String>()
                    .starts_with(name),
                "{lines:?}"
            );
            assert!(line.ends_with(' '), "{lines:?}");
            let cell = &rows[i][badge];
            match id.as_str() {
                "local/a" | "local/c" => assert_eq!(cell.ch, '•'),
                "local/b" => assert_eq!(cell.ch, '★'),
                "local/plain" | "agent/neon" => {
                    assert_eq!(cell.ch, ' ');
                    continue;
                }
                _ => assert_eq!(cell.ch, '!', "{lines:?}"),
            }
            assert_eq!(cell.style, DIM);
        }
        if w == 22 {
            assert!(!lines[0].contains("400k"));
            continue;
        }
        let peer = lines.iter().find(|line| line.contains("neon")).unwrap();
        assert!(column(peer, "ACP") > column(peer, "128k") + 4, "{lines:?}");
        for text in ["400k", "1.0M", "64k", "128k"] {
            let i = lines.iter().position(|line| line.contains(text)).unwrap();
            let start = column(&lines[i], text);
            assert_eq!(
                start + text.len(),
                column(&lines[0], "400k") + 4,
                "{lines:?}"
            );
            assert!(
                rows[i][start..start + text.len()]
                    .iter()
                    .all(|c| c.style == DIM)
            );
        }
        if w >= 42 {
            for note in ["conflict", "unavailable"] {
                assert!(lines.iter().any(|line| line.contains(note)), "{lines:?}");
            }
        }
    }
}

#[test]
fn model_picker_aligns_providers_across_statuses_and_keeps_cursor_separate() {
    let mut app = TuiApp::new(36, 12);
    let id = "openai-codex/very-long-model-name-instruct";
    app.start_models("");
    let token = app.models_request().unwrap();
    let peer = "agent/gpt";
    let mut catalog = crate::ModelCatalog::from(vec![row(id), row(peer)]);
    catalog.agents.insert("agent".into());
    catalog.facts.entry(id.into()).or_default().context = Some(400_000);
    catalog.facts.entry(peer.into()).or_default().context = Some(64_000);
    app.model_rows(&(), token, Ok(catalog), Some(Ok(())));
    let menu = app.session.menu.as_mut().unwrap();
    menu.active = Some(Choice::Model(id.into()));
    let MenuScreen::Models(browser) = &mut menu.screen else {
        panic!()
    };
    browser.default_model = menu.active.clone();
    menu.filter(Some(Choice::Model(peer.into())));
    for w in [36, 42, 48, 80, 100] {
        let mut frame = crate::Frame::new(w, 2);
        crate::app::model_list::paint(&mut frame, menu, 0..2, true);
        let lines: Vec<String> = frame
            .cells()
            .chunks(usize::from(w))
            .map(|cells| cells.iter().map(|cell| cell.ch).collect())
            .collect();
        let current = lines.iter().find(|line| line.contains('✓')).unwrap();
        let cursor = lines.iter().find(|line| line.contains('›')).unwrap();
        assert!(cursor.contains("gpt") && !cursor.contains('✓'));
        assert!(current.contains("✓★ very-"), "{lines:?}");
        let column = |line: &str, text: &str| line.split_once(text).unwrap().0.chars().count();
        assert_eq!(column(current, "very-"), column(cursor, "gpt"), "{lines:?}");
        assert_eq!(
            column(current, "open"),
            column(cursor, "agent"),
            "{lines:?}"
        );
        assert_eq!(
            column(current, "400k") + 4,
            column(cursor, "64k") + 3,
            "{lines:?}"
        );
        assert!(
            cursor.trim_end().ends_with("ACP") && cursor.ends_with(' '),
            "{lines:?}"
        );
    }
}

#[test]
fn catalog_groups_preferred_providers_without_pinning_older_models() {
    let mut models = crate::ModelCatalog::from(["a/m", "z/old", "b/m", "z/new"].map(row).to_vec());
    for (id, date) in [("z/old", "2025-01-01"), ("z/new", "2026-01-01")] {
        models.facts.entry(id.into()).or_default().released = Some(date.into());
    }
    let (rows, _) = catalog(
        models,
        Some(&Choice::Model("z/old".into())),
        Some(&Choice::Model("b/m".into())),
    );
    assert_eq!(
        rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        ["z/new", "z/old", "b/m", "a/m"]
    );
}

#[test]
fn version_search_keeps_api_and_codex_variants_together() {
    let ids = [
        "openai-codex/gpt-6.3-astra",
        "openai-codex/gpt-6.2-sol",
        "openai/gpt-6.3-astra",
        "openai/gpt-6.2-sol",
    ];
    let rows = Choice::rows(ids.map(row).to_vec(), Choice::Model);
    assert_eq!(
        rank(&rows, "6.")
            .iter()
            .map(|r| r.label.as_str())
            .collect::<Vec<_>>(),
        ids
    );
}
