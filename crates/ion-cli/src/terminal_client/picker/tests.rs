use super::*;
use std::path::Path;
use std::time::UNIX_EPOCH;
use tokio::{
    sync::oneshot,
    time::{Duration, timeout},
};

fn file_request() -> PickerRequest {
    PickerRequest::Files(FileScope::Project(PathBuf::new()))
}

fn session_request(current_id: &str) -> PickerRequest {
    PickerRequest::Sessions(SessionRequest {
        catalog: SessionCatalog::new(PathBuf::new(), None),
        browser: SessionBrowser::Active(current_id.into()),
        all_workspaces: false,
    })
}

// A held blocking step models filesystem I/O that cannot be interrupted.
// This is test-owned work, not a production fault or timing hook.
fn held_job(
    request: PickerRequest,
    title: &'static str,
    result: Result<PickerOutput>,
) -> (Pickers, oneshot::Sender<()>) {
    let (release, held) = oneshot::channel();
    let mut pickers = Pickers::default();
    pickers.open(Picker {
        title,
        query: "draft query".into(),
        selected: 0,
        items: Vec::new(),
    });
    pickers.job = Some(PickerJob {
        request,
        stop: CancellationToken::new(),
        task: tokio::task::spawn_blocking(move || {
            held.blocking_recv().unwrap();
            result
        }),
        session_batches: None,
    });
    (pickers, release)
}

fn held_file_job(result: Result<PickerOutput>) -> (Pickers, oneshot::Sender<()>) {
    let (mut pickers, release) = held_job(file_request(), "Choose file", result);
    pickers.active = None;
    (pickers, release)
}

fn held_session_job(result: Result<PickerOutput>) -> (Pickers, oneshot::Sender<()>) {
    held_job(
        session_request("019abcde-f012-3456-789a-bcdef0123456"),
        "Resume session",
        result,
    )
}

fn account_request() -> (PickerRequest, &'static str) {
    use crate::chatgpt::AccountAction;
    use crate::terminal_client::plan::PlanRequest;
    use std::sync::Arc;

    let request = PlanRequest::SignIn {
        action: AccountAction::SignIn(None),
        setup: false,
    };
    let title = request.title();
    (
        PickerRequest::Account(
            Arc::new(ion_app::Host::new(PathBuf::new(), PathBuf::new())),
            request,
        ),
        title,
    )
}

#[tokio::test]
async fn account_cancellation_waits_for_the_join_and_reports_a_late_saved_sign_in() {
    let (request, title) = account_request();
    let (mut pickers, release) = held_job(
        request,
        title,
        Ok(PickerOutput::AccountNotice("ChatGPT sign-in saved".into())),
    );
    pickers.cancel_account();
    assert!(pickers.account_busy());
    assert_eq!(pickers.loading_label(), "cancelling…");
    assert!(pickers.job.as_ref().unwrap().stop.is_cancelled());
    release.send(()).unwrap();
    assert_eq!(
        pickers.complete().await.as_deref(),
        Some("ChatGPT sign-in saved")
    );
    assert!(!pickers.account_busy());
    assert!(pickers.active().is_none());
}

#[tokio::test]
async fn a_returned_account_picker_owns_its_notice() {
    let (request, title) = account_request();
    let (mut pickers, release) = held_job(
        request,
        title,
        Ok(PickerOutput::AccountPicker(
            Box::new(Picker {
                title: "Choose ChatGPT account",
                query: String::new(),
                selected: 0,
                items: vec![],
            }),
            Some("Signed in to ChatGPT.".into()),
        )),
    );
    release.send(()).unwrap();
    assert!(
        pickers.complete().await.is_none(),
        "do not repeat the notice in the outer status"
    );
    let rows = pickers.painted_rows(76, 12, &Theme::default());
    assert_eq!(
        rows.iter()
            .filter(|row| row.to_string() == "Signed in to ChatGPT.")
            .count(),
        1
    );
}

fn files(path: &str) -> Result<PickerOutput> {
    Ok(PickerOutput::Files {
        paths: vec![path.into()],
        limited: false,
    })
}

fn session_row(path: &str, updated: SystemTime) -> SessionBrowseEntry {
    SessionBrowseEntry {
        summary: ion_app::SessionSummary {
            id: uuid::Uuid::new_v4(),
            path: path.into(),
            cwd: Some("/workspace".into()),
            name: Some("saved task".into()),
            preview: Some("saved prompt".into()),
            latest_prompt: None,
            model: None,
            turns: 2,
            updated,
        },
        conversation: String::new(),
    }
}

fn sessions(path: &str) -> Result<PickerOutput> {
    let mut row = session_row(path, UNIX_EPOCH);
    row.summary.id = "019abcde-f012-3456-789a-bcdef0123456".parse().unwrap();
    Ok(PickerOutput::Sessions(vec![row]))
}

fn open_labels(labels: &[&str]) -> Pickers {
    let mut pickers = Pickers::default();
    pickers.open(Picker {
        title: "Resume session",
        query: String::new(),
        selected: 0,
        items: labels
            .iter()
            .map(|label| PickerItem {
                label: (*label).into(),
                detail: None,
                value: PickerValue::Login((*label).into()),
            })
            .collect(),
    });
    pickers
}

#[test]
fn settings_space_requires_a_press_but_query_spaces_still_repeat() {
    let keys = KeyBindings::default();
    let space = KeyEvent::new(KeyCode::Char(' '), Modifiers::NONE);
    let held = KeyEvent {
        repeat: true,
        ..space
    };
    let mut settings = open_labels(&["Output detail"]);
    settings.active.as_mut().unwrap().items[0].value = PickerValue::Setting(
        super::super::configuration::Setting::Output(crate::tool_output::OutputDetail::Expanded),
    );
    settings.painted_rows(80, 8, &Theme::default());
    assert!(settings.key(held, &keys).is_none());
    assert_eq!(settings.active().unwrap().query, "");
    assert!(matches!(
        settings.key(space, &keys),
        Some(PickerValue::Setting(_))
    ));
    settings.painted_rows(80, 8, &Theme::default());
    assert!(settings.key(held, &keys).is_none());
    assert_eq!(settings.active().unwrap().query, "");

    let mut query = open_labels(&["Login provider"]);
    for picker in [&mut query, &mut settings] {
        picker.insert("query");
        picker.key(held, &keys);
        picker.key(held, &keys);
        assert_eq!(picker.active().unwrap().query, "query  ");
    }
}

#[test]
fn model_search_prefers_exact_names_and_ranks_abbreviations_within_scope() {
    let identity = |model: &str| ModelRef {
        provider: "fixture".into(),
        model: model.into(),
    };
    let mut picker = Picker {
        title: "Model",
        query: "GPT-4O".into(),
        selected: 0,
        items: ["gpt-4o-mini", "gpt-40-orange", "vendor/gpt-4o", "gpt-4o"]
            .into_iter()
            .map(|name| PickerItem {
                label: format!("fixture/{name}"),
                detail: None,
                value: PickerValue::Model {
                    route: identity(name),
                    ready: true,
                },
            })
            .collect(),
    };
    assert_eq!(picker.matches(false, None), [2, 3, 0, 1]);
    let scope = [identity("gpt-4o-mini"), identity("gpt-4o")];
    assert_eq!(picker.matches(false, Some(&scope)), [3, 0]);
    picker.query = "fix g4om".into();
    assert_eq!(picker.matches(false, None), [0]);
    picker.query.clear();
    assert_eq!(picker.matches(false, Some(&scope)), [0, 3]);
}

#[test]
fn scoped_model_matches_deduplicate_routes_and_keep_preference_order() {
    let identity = |model: &str| ModelRef {
        provider: "fixture".into(),
        model: model.into(),
    };
    let mut picker = Picker {
        title: "Choose model",
        query: String::new(),
        selected: 0,
        items: ["first", "second", "first", "outside"]
            .into_iter()
            .map(|model| PickerItem {
                label: format!("fixture/{model}"),
                detail: None,
                value: PickerValue::Model {
                    route: identity(model),
                    ready: true,
                },
            })
            .collect(),
    };
    picker.items.push(PickerItem {
        label: "ChatGPT plan".into(),
        detail: None,
        value: PickerValue::Plan(super::super::plan::PlanRequest::ModelAccounts(identity(
            "first",
        ))),
    });
    let scope = [identity("second"), identity("first")];
    assert_eq!(picker.matches(false, Some(&scope)), [1, 0, 4]);
    assert_eq!(picker.matches(false, None), [0, 1, 2, 3, 4]);
    picker.query = "ChatGPT plan".into();
    assert_eq!(picker.matches(false, Some(&scope)), [4]);
    assert_eq!(picker.matches(false, Some(&[])), [4]);
    picker.query = "first".into();
    assert_eq!(picker.matches(false, Some(&scope)), [0]);
    picker.query = "outside".into();
    assert!(picker.matches(false, Some(&scope)).is_empty());
    assert_eq!(picker.matches(false, None), [3]);
    picker.query.clear();
    picker.selected = 2;
    let mut pickers = Pickers::default();
    pickers.open(picker);
    pickers.models = Some(ModelScope {
        identities: scope.into(),
        scoped: false,
    });
    let keys = KeyBindings::default();
    pickers.painted_rows(100, 10, &Theme::default());
    pickers.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), &keys);
    assert!(
        matches!(pickers.selected_value(), Some(PickerValue::Model { route: model, .. }) if model == &identity("first")),
        "deduplication must retain the selected identity, not its disappearing duplicate row index"
    );
    assert!(
        pickers
            .key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), &keys)
            .is_none()
    );
}

#[test]
fn pages_use_painted_list_rows_without_reusing_confirmation_authority() {
    let labels = (0..16)
        .map(|index| format!("choice {index}"))
        .collect::<Vec<_>>();
    let labels = labels.iter().map(String::as_str).collect::<Vec<_>>();
    let mut pickers = open_labels(&labels);
    let keys = KeyBindings::default();
    let page_down = KeyEvent::new(KeyCode::PageDown, Modifiers::NONE);
    let page_up = KeyEvent::new(KeyCode::PageUp, Modifiers::NONE);
    let confirm = KeyEvent::new(KeyCode::Enter, Modifiers::NONE);
    pickers.painted_rows(80, 5, &Theme::default()); // Title plus four choices.
    pickers.key(page_down, &keys);
    assert_eq!(pickers.active().unwrap().selected, 4);
    pickers.key(page_down, &keys); // Repeat before repaint uses the same page size.
    assert_eq!(pickers.active().unwrap().selected, 8);
    assert!(pickers.key(confirm, &keys).is_none());
    pickers.key(page_up, &keys);
    assert_eq!(pickers.active().unwrap().selected, 4);
    pickers.key(page_up, &keys);
    pickers.key(page_up, &keys);
    assert_eq!(pickers.active().unwrap().selected, 0);
    for _ in 0..10 {
        pickers.key(page_down, &keys);
    }
    assert_eq!(pickers.active().unwrap().selected, 15);
    pickers.key(page_up, &keys);
    assert_eq!(pickers.active().unwrap().selected, 11);
    assert!(pickers.key(confirm, &keys).is_none());
    pickers.painted_rows(80, 3, &Theme::default()); // Resize: only two choices fit.
    pickers.key(page_up, &keys);
    assert_eq!(pickers.active().unwrap().selected, 9);
    assert!(pickers.key(confirm, &keys).is_none());
    pickers.painted_rows(80, 3, &Theme::default());
    assert!(pickers.key(confirm, &keys).is_some());
}

#[test]
fn pages_respect_filtered_metadata_and_only_published_geometry() {
    let mut pickers = open_labels(&["kept one", "other", "kept two", "kept three", "kept four"]);
    let keys =
        KeyBindings::parse(br#"{"tui.select.pageUp":"ctrl+b","tui.select.pageDown":"ctrl+f"}"#)
            .unwrap();
    let down = KeyEvent::new(KeyCode::Char('f'), Modifiers::CONTROL);
    let up = KeyEvent::new(KeyCode::Char('b'), Modifiers::CONTROL);
    pickers.insert("kept");
    pickers.active.as_mut().unwrap().items[0].detail = Some("detail one\ndetail two".into());
    pickers.painted_rows(80, 5, &Theme::default()); // Title, two detail rows, two choices.
    pickers.key(down, &keys);
    assert_eq!(pickers.active().unwrap().selected, 2); // Filtered ordinal, not item index.
    assert!(
        matches!(pickers.selected_value(), Some(PickerValue::Login(value)) if value == "kept three")
    );
    pickers.key(up, &keys);
    assert_eq!(pickers.active().unwrap().selected, 0);

    let stale = pickers.rows(80, 5, &Theme::default()).paint;
    pickers.key(down, &keys); // Preparation alone grants no page extent.
    assert_eq!(pickers.active().unwrap().selected, 0);
    let current = pickers.rows(80, 4, &Theme::default()).paint; // One choice.
    pickers.observe_paint(current);
    pickers.key(down, &keys);
    assert_eq!(pickers.active().unwrap().selected, 1);
    pickers.observe_paint(stale); // An older frame physically overwrote the new one.
    pickers.key(down, &keys);
    assert_eq!(pickers.active().unwrap().selected, 1);

    pickers.insert("no matches");
    pickers.painted_rows(80, 5, &Theme::default());
    pickers.key(down, &keys);
    assert_eq!(pickers.active().unwrap().selected, 0);
    assert!(pickers.selected_value().is_none());

    let rows = pickers.controls(&keys, 40);
    assert!(rows.join(" ").contains("Ctrl-B/Ctrl-F page"));
    assert!(
        rows.iter()
            .all(|row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= 40)
    );
}

#[test]
fn query_cursor_motion_keeps_selection_but_mid_query_edits_revoke_it() {
    let mut pickers = open_labels(&["a👩‍💻z", "a👩‍💻z alternative"]);
    let keys = KeyBindings::default();
    pickers.insert("a👩‍💻z");
    pickers.move_selection(true, 1);
    pickers.painted_rows(80, 8, &Theme::default());
    pickers.key(KeyEvent::new(KeyCode::Left, Modifiers::NONE), &keys);
    assert_eq!(pickers.query_cursor(), "a👩‍💻".len());
    assert_eq!(pickers.active().unwrap().selected, 1);
    pickers.key(KeyEvent::new(KeyCode::Backspace, Modifiers::NONE), &keys);
    assert_eq!(pickers.active().unwrap().query, "az");
    assert_eq!(pickers.active().unwrap().selected, 0);
    assert!(
        pickers
            .key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), &keys)
            .is_none()
    );
    pickers.insert("👩‍💻");
    assert_eq!(pickers.active().unwrap().query, "a👩‍💻z");
}

#[test]
fn query_backspace_removes_one_whole_grapheme_and_requires_repaint() {
    for (keys, key) in [
        (
            KeyBindings::default(),
            KeyEvent::new(KeyCode::Backspace, Modifiers::NONE),
        ),
        (
            KeyBindings::parse(br#"{"tui.editor.deleteCharBackward":["ctrl+q"]}"#).unwrap(),
            KeyEvent::new(KeyCode::Char('q'), Modifiers::CONTROL),
        ),
    ] {
        for suffix in ["e\u{301}", "👍🏽", "👩‍💻", "🇺🇸🇨🇦", "กำ", ""] {
            let mut pickers = open_labels(&["anchor first", "anchor second"]);
            pickers.insert("anchor ");
            pickers.insert(suffix);
            pickers.painted_rows(80, 10, &Theme::default());
            pickers.key(key, &keys);
            let expected = match suffix {
                "🇺🇸🇨🇦" => "anchor 🇺🇸",
                "" => "anchor",
                _ => "anchor ",
            };
            assert_eq!(pickers.active().unwrap().query, expected, "{suffix:?}");
            assert!(
                pickers
                    .key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), &keys)
                    .is_none(),
                "an edited query must revoke the old painted candidate"
            );
            assert!(pickers.active().is_some());
        }
    }
    let mut pickers = open_labels(&["anchor"]);
    let keys = KeyBindings::default();
    pickers.key(KeyEvent::new(KeyCode::Backspace, Modifiers::NONE), &keys);
    assert!(pickers.active().unwrap().query.is_empty());
}

#[test]
fn confirmation_requires_the_selected_candidate_in_the_latest_frame() {
    let mut pickers = open_labels(&["alpha", "beta"]);
    assert!(pickers.painted_rows(80, 0, &Theme::default()).is_empty());
    assert!(
        pickers
            .key(
                KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
                &KeyBindings::default()
            )
            .is_none()
    );
    assert!(pickers.active().is_some());

    let marker_only = pickers.painted_rows(2, 10, &Theme::default());
    assert_eq!(
        marker_only[1..]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["›", " "]
    );
    assert!(
        pickers
            .key(
                KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
                &KeyBindings::default()
            )
            .is_none()
    );
    assert!(pickers.active().is_some());

    let ellipsis_only = pickers.painted_rows(3, 10, &Theme::default());
    assert_eq!(
        ellipsis_only[1..]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["› …", "  …"]
    );
    assert!(
        pickers
            .key(
                KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
                &KeyBindings::default()
            )
            .is_none()
    );
    assert!(pickers.active().is_some());

    let rows = pickers.painted_rows(80, 10, &Theme::default());
    assert!(rows.iter().any(|row| row.to_string() == "› alpha"));
    assert!(matches!(
        pickers.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), &KeyBindings::default()),
        Some(PickerValue::Login(value)) if value == "alpha"
    ));
    assert!(pickers.active().is_none());

    let mut pickers = open_labels(&["alpha", "beta"]);
    pickers.painted_rows(80, 10, &Theme::default());
    pickers.painted_rows(1, 10, &Theme::default());
    assert!(
        pickers
            .key(
                KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
                &KeyBindings::default()
            )
            .is_none()
    );
    pickers.painted_rows(80, 10, &Theme::default());
    pickers.key(
        KeyEvent::new(KeyCode::Char('b'), Modifiers::NONE),
        &KeyBindings::default(),
    );
    assert!(
        pickers
            .key(
                KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
                &KeyBindings::default()
            )
            .is_none()
    );
    assert_eq!(pickers.active().unwrap().query, "b");
    let rows = pickers.painted_rows(80, 10, &Theme::default());
    assert!(rows.iter().any(|row| row.to_string() == "› beta"));
    assert!(matches!(
        pickers.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), &KeyBindings::default()),
        Some(PickerValue::Login(value)) if value == "beta"
    ));
}

#[tokio::test]
async fn dismissal_retains_join_and_coalesces_restarts_without_stale_publication() {
    let root = std::env::temp_dir().join(format!("ion-discovery-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("current.rs"), "current").unwrap();
    let (mut pickers, release) = held_file_job(files("stale.rs"));
    let original = pickers.job.as_ref().unwrap().task.id();
    // Cancelling the completion future must not remove/detach its handle.
    assert!(
        timeout(Duration::from_millis(10), pickers.complete())
            .await
            .is_err()
    );
    pickers.cancel_files();
    assert!(pickers.active().is_none());
    assert!(pickers.job.as_ref().unwrap().stop.is_cancelled());
    for scope in [
        FileScope::Project(root.join("superseded")),
        FileScope::Directory(root.clone()),
    ] {
        pickers.request_files(&scope);
        assert_eq!(pickers.job.as_ref().unwrap().task.id(), original);
    }
    release.send(()).unwrap();
    assert!(pickers.complete().await.is_none());
    assert!(pickers.active().is_none());
    assert!(pickers.files(&FileScope::Directory(root.clone())).is_none());
    assert!(pickers.complete().await.is_none());
    assert_eq!(
        pickers.files(&FileScope::Directory(root.clone())).unwrap(),
        ["current.rs"]
    );
    pickers.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn session_results_cannot_replace_a_new_model_picker() {
    let (mut pickers, release) = held_session_job(sessions("/saved"));
    pickers.open(Picker {
        title: "Choose model",
        query: "model query".into(),
        selected: 0,
        items: Vec::new(),
    });
    assert!(pickers.job.as_ref().unwrap().stop.is_cancelled());
    release.send(()).unwrap();
    assert!(pickers.complete().await.is_none());
    assert_eq!(pickers.active().unwrap().title, "Choose model");
    assert_eq!(pickers.active().unwrap().query, "model query");
    assert!(pickers.active().unwrap().items.is_empty());
    assert!(!pickers.has_job());
    pickers.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_worker_joins_before_files_can_replace_it() {
    let root = std::env::temp_dir().join(format!("ion-discovery-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("current.rs"), "current").unwrap();
    let (mut pickers, release) = held_session_job(sessions("stale.sqlite"));
    let original = pickers.job.as_ref().unwrap().task.id();
    for cwd in [root.join("superseded"), root.clone()] {
        pickers.request_files(&FileScope::Project(cwd));
        assert_eq!(pickers.job.as_ref().unwrap().task.id(), original);
    }
    release.send(()).unwrap();
    // The cancelled Session result cannot publish into file completion.
    assert!(pickers.complete().await.is_none());
    assert!(pickers.active().is_none());
    assert!(pickers.files(&FileScope::Project(root.clone())).is_none());
    assert!(pickers.complete().await.is_none());
    assert_eq!(
        pickers.files(&FileScope::Project(root.clone())).unwrap(),
        ["current.rs"]
    );
    pickers.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_owned_work_and_reports_errors_even_after_dismissal() {
    for (request, title) in [
        (file_request(), "Choose file"),
        (
            session_request("019abcde-f012-3456-789a-bcdef0123456"),
            "Resume session",
        ),
        account_request(),
    ] {
        for failing in [false, true] {
            let result = if failing {
                Err(anyhow::anyhow!("picker worker failure"))
            } else {
                match request {
                    PickerRequest::Files(_) => files("late.rs"),
                    PickerRequest::Sessions(_) => sessions("/late.sqlite"),
                    PickerRequest::Account(..) => {
                        Ok(PickerOutput::AccountNotice("ChatGPT sign-in saved".into()))
                    }
                }
            };
            let (mut pickers, release) = held_job(request.clone(), title, result);
            pickers.close();
            assert!(
                timeout(Duration::from_millis(10), pickers.shutdown())
                    .await
                    .is_err()
            );
            assert!(pickers.has_job());
            release.send(()).unwrap();
            let result = pickers.shutdown().await;
            assert_eq!(result.is_err(), failing);
            if let Err(error) = result {
                assert!(format!("{error:#}").contains("picker worker failure"));
            }
            assert!(!pickers.has_job());
            assert!(pickers.active().is_none());
        }
    }
}

#[test]
fn session_search_matches_independent_metadata_fields_not_painted_labels() {
    let summaries = [
        (
            "00000000-0000-4000-8000-123456789abc",
            Some("Beta Fix"),
            "/work/AlphaProject",
            "needle haystack",
            Some("Normalize slug case"),
            "need old orchid notes later confirmed violet ledger",
        ),
        (
            "11111111-1111-4111-8111-abcdef012345",
            None,
            "/work/Other",
            "B e t a",
            None,
            "unrelated",
        ),
        (
            "22222222-2222-4222-8222-987654321abc",
            Some("École4 API2"),
            "/work/café",
            "tab\tline\nend",
            None,
            "",
        ),
    ]
    .into_iter()
    .map(
        |(id, name, cwd, preview, latest_prompt, conversation)| SessionBrowseEntry {
            summary: ion_app::SessionSummary {
                id: id.parse().unwrap(),
                path: id.into(),
                name: name.map(str::to_owned),
                cwd: Some(cwd.into()),
                preview: Some(preview.into()),
                latest_prompt: latest_prompt.map(str::to_owned),
                model: None,
                turns: 1,
                updated: UNIX_EPOCH,
            },
            conversation: conversation.into(),
        },
    )
    .collect();
    let mut picker = Picker {
        title: "Resume session",
        query: String::new(),
        selected: 0,
        items: session_items(
            summaries,
            Some("00000000-0000-4000-8000-123456789abc"),
            false,
            UNIX_EPOCH,
        ),
    };
    for (query, expected) in [
        ("alpha beta", vec![0]),
        ("123456789abc", vec![0]),
        ("btfx alphprj", vec![0]),
        ("\"beta fix\" needle", vec![0]),
        ("\"beta needle\"", vec![]),
        ("\"needle    haystack\"", vec![0]),
        ("needle \"slug case\"", vec![0]),
        ("orchid \"ViOLET ledger\"", vec![0]),
        ("ochnot", vec![]), // Conversation is literal, not fuzzy.
        ("beta", vec![0]),  // Preview characters do not acquire fuzzy matching.
        ("[current]", vec![]),
        ("needle missing", vec![]),
        ("\"beta", vec![]),
        ("ÉCL4 CAFÉ", vec![2]),
        ("api4", vec![2]),
        ("2api", vec![2]),
        ("4ecole", vec![]),
        ("\"tab line\"", vec![2]),
        ("tabline", vec![]),
        ("\"\" \" \"", vec![0, 1, 2]),
        ("", vec![0, 1, 2]),
    ] {
        picker.query = query.into();
        assert_eq!(picker.matches(false, None), expected, "{query}");
    }
    picker.query = "alpha beta".into();
    assert_eq!(picker.matches(true, None), [0]);
    picker.query = "other".into();
    assert_eq!(picker.matches(false, None), [1]);
    assert!(picker.matches(true, None).is_empty());
}

#[tokio::test]
async fn named_sessions_filter_metadata_without_rescanning_or_accepting_stale_rows() {
    let request = session_request("current");
    let summaries = [
        ("/unnamed", None),
        ("/named", Some("Task")),
        ("/blank", Some(" \t")),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (path, name))| SessionBrowseEntry {
        summary: ion_app::SessionSummary {
            id: uuid::Uuid::new_v4(),
            path: path.into(),
            cwd: Some("/workspace".into()),
            name: name.map(str::to_owned),
            // A preview mentioning names must not make an unnamed Session named.
            preview: Some("saved named prompt".into()),
            latest_prompt: None,
            model: None,
            turns: 1,
            updated: UNIX_EPOCH + Duration::from_secs(3 - index as u64),
        },
        conversation: String::new(),
    })
    .collect();
    let (mut pickers, release) = held_job(
        request.clone(),
        "Resume session",
        Ok(PickerOutput::Sessions(summaries)),
    );
    let PickerRequest::Sessions(request) = request else {
        unreachable!()
    };
    pickers.sessions = Some(request);
    pickers.active.as_mut().unwrap().query = "saved".into();
    let keys = KeyBindings::default();
    let toggle = KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL);
    let enter = KeyEvent::new(KeyCode::Enter, Modifiers::NONE);
    let worker = pickers.job.as_ref().unwrap().task.id();
    pickers.key(
        KeyEvent {
            repeat: true,
            ..toggle
        },
        &keys,
    );
    assert!(!pickers.named_only);
    pickers.key(toggle, &keys);
    pickers.key(
        KeyEvent {
            repeat: true,
            ..toggle
        },
        &keys,
    );
    assert!(pickers.named_only);
    assert_eq!(pickers.job.as_ref().unwrap().task.id(), worker);
    release.send(()).unwrap();
    assert!(pickers.complete().await.is_none());
    assert!(
        pickers.painted_rows(100, 10, &Theme::default())[0]
            .to_string()
            .contains("1 match(es)")
    );
    assert_eq!(pickers.active().unwrap().query, "saved");
    assert!(!pickers.has_job());

    pickers.key(toggle, &keys);
    assert!(
        pickers.painted_rows(100, 10, &Theme::default())[0]
            .to_string()
            .contains("3 match(es)")
    );
    assert_eq!(
        pickers.active().unwrap().selected,
        1,
        "selected Session survives"
    );
    pickers.key(KeyEvent::new(KeyCode::Up, Modifiers::NONE), &keys);
    pickers.painted_rows(100, 10, &Theme::default());
    pickers.key(toggle, &keys);
    assert!(
        pickers.key(enter, &keys).is_none(),
        "old rows authorize nothing"
    );
    pickers.painted_rows(100, 10, &Theme::default());
    assert!(
        matches!(pickers.key(enter, &keys), Some(PickerValue::Session { path, .. }) if path == Path::new("/named"))
    );
    assert!(pickers.active().is_none());
}

#[tokio::test]
async fn partial_resume_rows_can_be_chosen_without_replacing_a_navigated_identity() {
    let (mut pickers, release) = held_session_job(sessions("/never published"));
    let job = pickers.job.as_mut().unwrap();
    let PickerRequest::Sessions(request) = &job.request else {
        unreachable!()
    };
    pickers.sessions = Some(request.clone());
    let (send, receive) = mpsc::channel(1);
    job.session_batches = Some(receive);
    pickers.active.as_mut().unwrap().query = "saved".into();
    let clock = |s| UNIX_EPOCH + Duration::from_secs(s);
    send.send(vec![
        session_row("/first", clock(2)),
        session_row("/chosen", clock(1)),
    ])
    .await
    .unwrap();
    assert!(pickers.complete().await.is_none());
    assert!(pickers.loading());
    pickers.move_selection(true, 1);
    pickers.painted_rows(100, 10, &Theme::default());
    send.send(vec![session_row("/newest", clock(3))])
        .await
        .unwrap();
    assert!(pickers.complete().await.is_none());
    let picker = pickers.active().unwrap();
    assert_eq!(picker.query, "saved");
    assert_eq!(picker.selected, 2);
    let enter = KeyEvent::new(KeyCode::Enter, Modifiers::NONE);
    let keys = KeyBindings::default();
    assert!(
        pickers.key(enter, &keys).is_none(),
        "old paint confers no authority"
    );
    pickers.painted_rows(100, 10, &Theme::default());
    assert!(
        matches!(pickers.key(enter, &keys), Some(PickerValue::Session {path, ..}) if path == Path::new("/chosen"))
    );
    assert!(pickers.has_job());
    assert!(send.is_closed());
    release.send(()).unwrap();
    pickers.shutdown().await.unwrap();
    assert!(!pickers.has_job());
}

#[tokio::test]
async fn session_scope_switch_keeps_query_and_joins_before_replacement() {
    let (mut pickers, release) = held_session_job(sessions("/stale"));
    let PickerRequest::Sessions(request) = &pickers.job.as_ref().unwrap().request else {
        unreachable!()
    };
    let mut request = request.clone();
    request.browser = SessionBrowser::Launch;
    pickers.sessions = Some(request);
    let (send, receive) = mpsc::channel(1);
    send.try_send(vec![session_row("/unpublished", UNIX_EPOCH)])
        .unwrap();
    pickers.job.as_mut().unwrap().session_batches = Some(receive);
    let scope = KeyEvent::new(KeyCode::Tab, Modifiers::NONE);
    let held = KeyEvent {
        repeat: true,
        ..scope
    };
    pickers.key(held, &KeyBindings::default());
    assert!(!pickers.sessions.as_ref().unwrap().all_workspaces);
    assert!(!pickers.job.as_ref().unwrap().stop.is_cancelled());
    assert!(pickers.waiting.is_none());
    pickers.key(
        KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL),
        &KeyBindings::default(),
    );
    pickers.key(
        KeyEvent::new(KeyCode::Tab, Modifiers::NONE),
        &KeyBindings::default(),
    );
    assert_eq!(pickers.active().unwrap().query, "draft query");
    assert!(pickers.sessions.as_ref().unwrap().all_workspaces);
    pickers.key(held, &KeyBindings::default());
    assert!(pickers.sessions.as_ref().unwrap().all_workspaces);
    assert!(
        pickers.painted_rows(100, 10, &Theme::default())[0]
            .to_string()
            .contains("named only")
    );
    assert!(pickers.job.as_ref().unwrap().stop.is_cancelled());
    assert!(send.is_closed());
    assert!(pickers.waiting.is_some());
    release.send(()).unwrap();
    assert!(pickers.complete().await.is_none());
    assert!(pickers.waiting.is_none());
    assert!(
        pickers.active().unwrap().items.is_empty(),
        "old scope was published"
    );
    pickers.complete().await;
    assert!(
        pickers.active().is_some(),
        "an empty scope must still allow Tab"
    );
    assert_eq!(pickers.active().unwrap().query, "draft query");
    assert!(
        pickers.painted_rows(100, 10, &Theme::default())[0]
            .to_string()
            .contains("named only")
    );
    assert!(
        pickers
            .key(
                KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
                &KeyBindings::default()
            )
            .is_none()
    );
    pickers.shutdown().await.unwrap();
}

#[tokio::test]
async fn completion_preserves_session_query_and_selection_and_surfaces_failures() {
    let (mut pickers, release) = held_session_job(sessions("/current"));
    pickers.active.as_mut().unwrap().query.clear();
    for character in "saved".chars() {
        pickers.key(
            KeyEvent::new(KeyCode::Char(character), Modifiers::NONE),
            &KeyBindings::default(),
        );
    }
    pickers.key(
        KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
        &KeyBindings::default(),
    );
    assert!(
        pickers.active().is_some(),
        "Enter cannot discard a pending query"
    );
    release.send(()).unwrap();
    assert!(pickers.complete().await.is_none());
    let picker = pickers.active().unwrap();
    assert_eq!(picker.query, "saved");
    assert_eq!(picker.selected, 0);
    assert!(picker.items[0].label.starts_with("[current]"));
    let detail = picker.items[0].detail.as_deref().unwrap();
    assert!(detail.contains("019abcde-f012-3456-789a-bcdef0123456"));
    assert!(detail.contains("2 turn(s)"));
    let rows = pickers.painted_rows(80, 10, &Theme::default());
    assert!(rows.iter().any(|row| row.to_string().starts_with("› ")));
    let Some(PickerValue::Session { path, .. }) = pickers.key(
        KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
        &KeyBindings::default(),
    ) else {
        panic!("no chosen Session")
    };
    assert_eq!(path, PathBuf::from("/current"));

    let (mut pickers, release) = held_session_job(Err(anyhow::anyhow!("read failed")));
    pickers.close();
    release.send(()).unwrap();
    let notice = pickers.complete().await.unwrap();
    assert!(notice.contains("Session discovery failed") && notice.contains("read failed"));
    assert!(pickers.active().is_none());
}

#[tokio::test]
async fn file_discovery_publishes_metadata_and_does_not_retry_failed_episodes() {
    let (mut pickers, release) = held_file_job(files("draft query.rs"));
    release.send(()).unwrap();
    assert!(pickers.complete().await.is_none());
    assert!(pickers.active().is_none());
    assert_eq!(
        pickers.files(&FileScope::Project(PathBuf::new())).unwrap(),
        ["draft query.rs"]
    );

    let (mut empty, release) = held_file_job(Ok(PickerOutput::Files {
        paths: Vec::new(),
        limited: false,
    }));
    release.send(()).unwrap();
    assert!(
        empty.complete().await.is_none(),
        "an optional completion miss is not a user-facing notice"
    );
    assert_eq!(
        empty.files(&FileScope::Project(PathBuf::new())),
        Some([].as_slice())
    );
    empty.shutdown().await.unwrap();

    let (mut pickers, release) = held_file_job(Err(anyhow::anyhow!("read failed")));
    release.send(()).unwrap();
    assert!(pickers.complete().await.unwrap().contains("read failed"));
    pickers.request_files(&FileScope::Project(PathBuf::new()));
    assert!(
        !pickers.has_job(),
        "drawing a failed episode must not retry I/O"
    );
    assert_eq!(
        pickers.files(&FileScope::Project(PathBuf::new())).unwrap(),
        Vec::<String>::new()
    );
    pickers.shutdown().await.unwrap();
}

#[test]
fn traversal_honors_cancellation_errors_and_symlink_policy() {
    let root = std::env::temp_dir().join(format!("ion-discovery-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("visible.rs"), "visible").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("visible.rs"), root.join("link.rs")).unwrap();
    let stop = CancellationToken::new();
    let PickerOutput::Files { paths, limited } =
        discover(&FileScope::Project(root.clone()), &stop).unwrap()
    else {
        panic!("cancelled unexpectedly")
    };
    assert_eq!(paths, ["visible.rs"]);
    assert!(!limited);
    stop.cancel();
    assert!(matches!(
        discover(&FileScope::Project(root.clone()), &stop).unwrap(),
        PickerOutput::Cancelled
    ));
    assert!(
        discover(
            &FileScope::Project(root.join("missing")),
            &CancellationToken::new()
        )
        .is_err()
    );
    // Linux permits raw-byte filenames; APFS rejects this fixture at creation.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStringExt;
        // Lossy completion could select a different valid UTF-8 filename.
        let name = std::ffi::OsString::from_vec(b"invalid-\xff.rs".to_vec());
        std::fs::write(root.join(name), "invalid path").unwrap();
        let error = discover(&FileScope::Project(root.clone()), &CancellationToken::new())
            .err()
            .expect("non-UTF-8 filenames must not be completed lossily");
        assert!(format!("{error:#}").contains("not valid UTF-8"));
    }
    std::fs::remove_dir_all(root).unwrap();
}
