//! Client custody/projection checks. Host's focused tests own queue, expansion,
//! stop/acceptance races and decoder lifetimes; do not duplicate those internals.
use super::activity::OperationKind;
use super::*;
use ion_ai::ModelRef;
use ion_app::{
    ControlUpdate, Delivery, Host, OperationOutcome, SavedSelection, SessionControl, Wire,
};
use std::sync::Arc;

#[test]
fn settlement_program_status_distinguishes_done_and_cancelled() {
    assert_eq!(
        settlement_program_status(&OperationOutcome::Turn(Ok("answer".into()))),
        ProgramStatus::Done
    );
    assert_eq!(
        settlement_program_status(&OperationOutcome::Turn(Err(
            ion_core::AgentError::Cancelled
        ))),
        ProgramStatus::Idle
    );
    assert_eq!(
        settlement_program_status(&OperationOutcome::Compact(Err(
            ion_core::AgentError::Cancelled
        ))),
        ProgramStatus::Idle
    );
    assert_eq!(
        settlement_program_status(&OperationOutcome::Turn(Err(
            ion_core::AgentError::EmptyPrompt
        ))),
        ProgramStatus::Error
    );
    assert_eq!(
        settlement_program_status(&OperationOutcome::NotDispatched(anyhow::anyhow!(
            "cold preflight failed"
        ))),
        ProgramStatus::Error
    );
    for (is_error, cancelled, expected) in [
        (false, false, ProgramStatus::Done),
        (true, false, ProgramStatus::Error),
        (true, true, ProgramStatus::Idle),
    ] {
        let output = ion_core::ToolOutput {
            value: serde_json::json!({"cancelled": cancelled}),
            images: vec![],
            artifacts: vec![],
            is_error,
        };
        assert_eq!(
            settlement_program_status(&OperationOutcome::Shell(Ok(output))),
            expected
        );
    }
}

#[tokio::test]
async fn preparation_without_an_operation_restores_the_retained_status() {
    let mut fixture = Fixture::new();
    for resting in [
        ProgramStatus::Idle,
        ProgramStatus::Done,
        ProgramStatus::Error,
    ] {
        let mut program = ProgramStatusState::default();
        program.settle(resting);
        let mut ui = Frontend {
            editor: Editor {
                attachments: vec![AttachmentSource::ImageFile(
                    fixture.root.join("missing.png"),
                )],
                ..Editor::default()
            },
            ..Frontend::default()
        };
        submit_editor(
            &mut fixture.control,
            &mut ui,
            Delivery::Start,
            EditorDraft::at_end("prepare image".into()),
        );
        assert_eq!(
            program.status(fixture.control.is_busy()),
            ProgramStatus::Working
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let update = fixture.control.next().await;
                assert!(
                    !matches!(update, ControlUpdate::Settled(_)),
                    "no operation should start"
                );
                let idle = matches!(update, ControlUpdate::Idle);
                program.observe(&update);
                assert!(
                    activity::apply(&mut ui, &fixture.control, update)
                        .unwrap()
                        .is_none()
                );
                if idle {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(!fixture.control.is_busy());
        assert_eq!(program.status(fixture.control.is_busy()), resting);
        program.blocked_auth = true;
        assert_eq!(program.status(false), ProgramStatus::BlockedAuth);
        program.blocked_auth = false;
        assert_eq!(program.status(false), resting);
        assert_eq!(ui.editor.draft, "prepare image");
        assert_eq!(ui.status, "Draft returned");
    }
    fixture.control.shutdown().await;
}

pub(super) struct Fixture {
    pub(super) root: PathBuf,
    pub(super) control: SessionControl<EditorDraft>,
    pub(super) host: Arc<Host>,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("ion-terminal-control-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(root.join(".git")).unwrap();
        let host = Arc::new(Host::new(root.join("config"), root.join("state")));
        let selected = host
            .models()
            .save_default(&SavedSelection {
                provider: "fixture".into(),
                model: "fixture".into(),
                endpoint: Some("http://127.0.0.1:1".into()),
                wire: Some(Wire::ChatCompletions),
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: true,
            })
            .unwrap();
        let session = Arc::new(Session::create(root.join("session.sqlite"), Some(&root)).unwrap());
        let setup = ion_app::CodingApplication::new(host.clone(), None)
            .setup(
                session,
                selected,
                None,
                None,
                host.resources(&root).unwrap(),
            )
            .unwrap();
        Self {
            root,
            control: setup.into_control(),
            host,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn missing_access_refuses_selection_and_returns_cold_compaction_source() {
    use ion_ai::{
        Content, ModelResponse, ModelStreamEvent, ResponseTermination, Role, Script,
        ScriptedModelService, Usage,
    };
    use ion_core::{Agent, ToolSet};
    use tokio_util::sync::CancellationToken;

    struct Routes {
        host: Arc<Host>,
        restricted: ion_app::Selection,
        initial: Arc<Agent>,
    }
    impl ion_app::Application for Routes {
        fn resources(&self, _: Option<&std::path::Path>) -> anyhow::Result<ion_app::Resources> {
            Ok(ion_app::Resources::new("fixture".into()))
        }
        fn runtime(
            &self,
            _: Option<&std::path::Path>,
            model: Option<&ModelRef>,
            _: Option<Arc<ion_app::QuestionCustody>>,
        ) -> anyhow::Result<ion_app::ApplicationRuntime> {
            let agent = if model == Some(&self.restricted.identity()) {
                self.host
                    .agent(&self.restricted, Arc::new(ToolSet::new([])))?
            } else {
                self.initial.clone()
            };
            Ok(ion_app::ApplicationRuntime::new(agent))
        }
    }

    let mut fixture = Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut selected = fixture
        .host
        .models()
        .save_default(&SavedSelection {
            provider: format!("fixture-{}", uuid::Uuid::now_v7()),
            model: "restricted".into(),
            endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
            wire: Some(Wire::ChatCompletions),
            api_key_env: Some("ION_TEST_ABSENT_COMPACTION_ACCESS_KEY".into()),
            gateway: Default::default(),
            context_window_tokens: None,
            max_output_tokens: None,
            image_input: true,
        })
        .unwrap();
    // Saved custom endpoints allow anonymous use. The fixture deliberately
    // installs a required-key route over loopback instead of a live catalog route.
    selected.requires_key = true;
    let routes = Arc::new(Routes {
        host: fixture.host.clone(),
        restricted: selected.clone(),
        initial: fixture.control.agent().clone(),
    });
    let catalog = fixture.host.sessions(
        fixture
            .control
            .session()
            .cwd()
            .map(std::path::Path::to_path_buf),
    );
    let mut binding = ion_app::SessionSetup::new(
        fixture.control.session().clone(),
        catalog.clone(),
        routes.clone(),
        None,
        None,
        None,
    )
    .unwrap()
    .into_control::<()>();
    binding.agent().select_model(binding.session()).unwrap();
    let old = binding.agent().model().clone();
    let error = binding.select_model(selected.identity()).await.unwrap_err();
    assert!(
        matches!(error.downcast_ref::<ion_core::AgentError>(), Some(ion_core::AgentError::Provider(error)) if error.kind == ion_ai::ProviderErrorKind::Authentication)
    );
    assert_eq!(binding.agent().model(), &old);
    assert_eq!(
        Session::inspect(binding.session().file_path().unwrap())
            .unwrap()
            .last_model
            .as_ref(),
        Some(&old)
    );

    binding.shutdown().await;

    // Seed a previously selected route without contacting any provider, then
    // reopen that saved model passively with its required credential absent.
    let path = fixture.root.join("saved.sqlite");
    let session = Arc::new(Session::create(&path, Some(&fixture.root)).unwrap());
    let agent = Agent::with_tool_set(
        Arc::new(ScriptedModelService::new([Script::Stream(vec![
            ModelStreamEvent::Completed(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    content: vec![Content::Text("historical answer".into())],
                    provider_replay: None,
                },
                usage: Usage::unknown(),
                termination: ResponseTermination::Completed,
                returned_model: None,
            }),
        ])])),
        Arc::new(ToolSet::new([])),
        selected.identity(),
    );
    agent.select_model(&session).unwrap();
    agent
        .submit(
            session.clone(),
            "historical question".into(),
            "fixture".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
    let before = session.view().unwrap().entries;
    let retired = session.retirement();
    drop(session);
    retired.join().await.unwrap();
    let session = Arc::new(Session::open(&path).unwrap());
    let mut control =
        ion_app::SessionSetup::new(session.clone(), catalog, routes, None, None, None)
            .unwrap()
            .into_control::<EditorDraft>();
    assert_eq!(control.agent().model(), &selected.identity());
    let mut ui = Frontend::default();
    let literal = "  /compact focus on 雪  ";
    let cursor = "  /compact focus".len();
    ui.editor.draft = literal.into();
    ui.editor.cursor = cursor;
    let Action::Command(CommandInput::Editor(source)) =
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None)
    else {
        panic!("compact editor command");
    };
    control.compact(Some("focus on 雪".into()), source).unwrap();
    let settlement = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match control.next().await {
                update @ ControlUpdate::Settled(_) => break update,
                ControlUpdate::Idle => panic!("compaction settled without a result"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    let error = activity::apply(&mut ui, &control, settlement)
        .unwrap()
        .unwrap();
    assert!(matches!(
        error.downcast_ref::<ion_core::AgentError>(),
        Some(ion_core::AgentError::CompactionAccess(_))
    ));
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        (literal, cursor)
    );
    assert_eq!(session.view().unwrap().entries, before);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    control.shutdown().await;
    fixture.control.shutdown().await;
}

#[test]
fn command_actions_own_exact_editor_sources() {
    for (literal, prefix) in [
        (" \t/model missing🦀  ", " \t/model missing🦀"),
        (
            "  /command:check 'two words' 🦀  ",
            "  /command:check 'two ",
        ),
        (" /quit argument ", " /quit ar"),
        ("  /editor  ", "  /e"),
    ] {
        let cursor = prefix.len();
        let mut ui = Frontend {
            editor: Editor {
                draft: literal.into(),
                cursor,
                attachments: vec![image("attached")],
                ..Editor::default()
            },
            ..Frontend::default()
        };
        let Action::Command(CommandInput::Editor(source)) =
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None)
        else {
            panic!("entered command must carry its original editor source");
        };
        assert_eq!(source.literal, literal);
        assert_eq!(source.cursor, cursor);
        assert!(ui.editor.draft.is_empty());
        assert_eq!(ui.editor.cursor, 0);
        assert_eq!(ui.editor.attachments.len(), 1);
        assert_note(&ui.editor.attachments[0], "attached");
        ui.restore_editor(source);
        assert_eq!(ui.editor.draft, literal);
        assert_eq!(ui.editor.cursor, cursor);
    }
    for literal in ["/quit", "  /exit  "] {
        let mut ui = Frontend {
            editor: Editor {
                draft: literal.into(),
                cursor: literal.len(),
                ..Editor::default()
            },
            ..Frontend::default()
        };
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
            Action::Quit
        ));
    }
}

#[test]
fn command_shortcuts_leave_editor_text_cursor_and_attachments_owned_by_editor() {
    for (key, builtin) in [
        ('x', Builtin::Copy),
        ('g', Builtin::Editor),
        ('l', Builtin::Model),
    ] {
        let mut ui = Frontend {
            editor: Editor {
                draft: "unsent 🦀 draft".into(),
                cursor: 3,
                attachments: vec![image("unsent")],
                ..Editor::default()
            },
            ..Frontend::default()
        };
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Char(key), Modifiers::CONTROL), None, None),
            Action::Command(CommandInput::Shortcut(command)) if command == builtin
        ));
        assert_eq!(ui.editor.draft, "unsent 🦀 draft");
        assert_eq!(ui.editor.cursor, 3);
        assert_eq!(ui.editor.attachments.len(), 1);
        assert_note(&ui.editor.attachments[0], "unsent");
    }
}

#[tokio::test]
async fn command_namespace_completes_and_never_becomes_a_model_prompt_or_queue() {
    let mut fixture = Fixture::new();
    fs::create_dir_all(fixture.host.config_root()).unwrap();
    fs::write(
        fixture.host.config_root().join("commands.json"),
        r#"{"commands":{"check":{"description":"Run checks","program":"true","args":[],"share_with_model":false}}}"#,
    )
    .unwrap();
    fixture.control.reload_resources().await.unwrap();
    let mut ui = Frontend::default();
    ui.insert("/command:ch");
    ui.refresh_completion(None, Some(fixture.control.commands()), false);
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Tab, Modifiers::NONE),
            None,
            Some(fixture.control.commands())
        ),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "/command:check ");
    ui.insert("a b");
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
            None,
            Some(fixture.control.commands())
        ),
        Action::Command(CommandInput::Editor(source))
            if source.literal == "/command:check a b" && source.cursor == source.literal.len()
    ));
    assert!(!fixture.control.is_busy());

    let source = EditorDraft::at_end("/command:check a b".into());
    ui.editor.draft = source.literal.clone();
    ui.editor.cursor = source.cursor;
    submit_editor(&mut fixture.control, &mut ui, Delivery::FollowUp, source);
    assert_eq!(ui.editor.draft, "/command:check a b");
    assert!(ui.status.contains("cannot be queued"));
    assert!(!fixture.control.is_busy());
    fixture.control.shutdown().await;
}

#[test]
fn command_overview_defers_argument_grammar_to_detailed_help() {
    let overview = Builtin::help(&KeyBindings::default());
    assert!(
        !overview.contains('['),
        "the overview must not dump argument grammars"
    );
    assert!(overview.contains("/help COMMAND"));
    assert!(overview.contains("/help keys"));
}

#[tokio::test]
async fn detailed_help_and_binding_orientation_are_presentation_not_input() {
    let mut fixture = Fixture::new();
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent 🦀".into(),
            cursor: 3,
            ..Editor::default()
        },
        ..Frontend::default()
    };
    ui.refresh_session(fixture.control.session()).unwrap();
    assert!(
        fixture
            .control
            .session()
            .view()
            .unwrap()
            .last_model
            .is_none()
    );
    let footer = orientation::rows(&ui, Some(fixture.control.agent().model()), 100, 2);
    assert_eq!(
        footer[1].to_string(),
        "fixture/fixture · reasoning default · /help"
    );
    command::handle_builtin(
        &mut fixture.control,
        &fixture.host,
        &mut ui,
        Builtin::Name,
        "Roadmap",
    )
    .unwrap();
    settle_io(&mut fixture.control, &mut ui).await;
    assert!(
        orientation::rows(&ui, Some(fixture.control.agent().model()), 100, 2)[0]
            .to_string()
            .contains("Roadmap")
    );
    for topic in ["model", "/thinking", "keys"] {
        let expected = notice_rows(
            &Builtin::help_for(topic, &KeyBindings::default()).unwrap(),
            79,
        );
        command::handle_builtin(
            &mut fixture.control,
            &fixture.host,
            &mut ui,
            Builtin::Help,
            topic,
        )
        .unwrap();
        assert!(
            ui.pending_history_rows(80)
                .windows(expected.len())
                .any(|rows| rows == expected)
        );
        conversation::fixtures::publish(&mut ui.conversation);
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            ("unsent 🦀", 3)
        );
        assert!(!fixture.control.is_busy());
        assert!(fixture.control.session().view().unwrap().entries.is_empty());
    }
    assert!(
        Builtin::help_for("model", &KeyBindings::default())
            .unwrap()
            .contains("/model [MODEL]")
    );
    assert!(
        command::handle_builtin(
            &mut fixture.control,
            &fixture.host,
            &mut ui,
            Builtin::Help,
            "missing"
        )
        .is_err()
    );
    command::handle_builtin(
        &mut fixture.control,
        &fixture.host,
        &mut ui,
        Builtin::New,
        "",
    )
    .unwrap();
    settle_io(&mut fixture.control, &mut ui).await;
    assert!(!ui.session_label.contains("Roadmap"));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn help_output_is_complete_publication_not_clipped_composer_chrome() {
    let mut fixture = Fixture::new();
    let mut ui = Frontend::default();
    ui.refresh_session(fixture.control.session()).unwrap();
    let expected = notice_rows(&Builtin::help(&KeyBindings::default()), 39);
    for _ in 0..2 {
        command::handle_builtin(
            &mut fixture.control,
            &fixture.host,
            &mut ui,
            Builtin::Help,
            "",
        )
        .unwrap();
        let pending = ui.pending_history_rows(40);
        assert!(
            pending.windows(expected.len()).any(|rows| rows == expected),
            "every help row must reach native publication, even for repeated explicit requests"
        );
        // Only successful physical publication acknowledges these rows.
        assert_eq!(ui.pending_history_rows(40), pending);
        conversation::fixtures::publish(&mut ui.conversation);
        assert!(ui.pending_history_rows(40).is_empty());
    }
    fixture.control.shutdown().await;
}

pub(super) async fn drain(control: &mut SessionControl<EditorDraft>, ui: &mut Frontend) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let update = control.next().await;
            let idle = matches!(update, ControlUpdate::Idle);
            assert!(activity::apply(ui, control, update).unwrap().is_none());
            if idle {
                break;
            }
        }
    })
    .await
    .unwrap();
    settle_io(control, ui).await;
}

pub(super) async fn settle_io(control: &mut SessionControl<EditorDraft>, ui: &mut Frontend) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            ui.session_io
                .start_refresh(
                    control,
                    &ui.conversation,
                    ui.footer.shows_context_estimate(),
                )
                .unwrap();
            if ui.session_io.has_read() {
                let finished = ui.session_io.complete().await;
                assert!(session_io::apply(control, ui, finished).unwrap().is_none());
            } else if ui.session_io.binding.is_some() {
                let update = control.next().await;
                assert!(activity::apply(ui, control, update).unwrap().is_none());
            } else {
                break;
            }
        }
    })
    .await
    .unwrap();
}

fn image(note: &str) -> AttachmentSource {
    let mut image = ion_ai::normalize_rgba(1, 1, vec![255, 0, 0, 255]).unwrap();
    image.note = Some(note.into());
    image.into()
}
fn assert_note(image: &AttachmentSource, expected: &str) {
    assert!(
        matches!(image, AttachmentSource::Image(ion_ai::LoadedImage { note: Some(note), .. }) if note == expected)
    );
}

#[test]
fn returned_drafts_never_merge_identical_text_or_attachment_associations() {
    let file = |name: &str| ion_app::attachments::TextFile {
        name: name.into(),
        text: format!("context for {name}"),
    };
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent".into(),
            cursor: 2,
            attachments: vec![image("unsent"), AttachmentSource::Text(file("unsent"))],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    ui.return_draft(
        EditorDraft {
            literal: "  same\n".into(),
            cursor: 1,
        },
        vec![image("first"), AttachmentSource::Text(file("first"))],
    );
    ui.return_draft(
        EditorDraft {
            literal: "  same\n".into(),
            cursor: 4,
        },
        vec![image("second"), AttachmentSource::Text(file("second"))],
    );
    assert_eq!(
        (
            ui.editor.draft.as_str(),
            ui.editor.cursor,
            ui.editor.recovered.len()
        ),
        ("unsent", 2, 2)
    );
    for (text, cursor, note) in [
        ("  same\n", 1, "first"),
        ("  same\n", 4, "second"),
        ("unsent", 2, "unsent"),
    ] {
        ui.recover_draft();
        assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), (text, cursor));
        assert_eq!(ui.editor.attachments.len(), 2);
        assert_note(&ui.editor.attachments[0], note);
        assert!(
            matches!(&ui.editor.attachments[1], AttachmentSource::Text(retained) if retained.name == note && retained.text == file(note).text)
        );
    }
    assert_eq!(ui.editor.recovered.len(), 2);
}

#[test]
fn editing_or_submitting_recalled_text_preserves_the_displaced_draft() {
    for edit in [false, true] {
        let mut ui = Frontend::default();
        ui.insert("original 雪");
        ui.editor.cursor = 3;
        ui.editor
            .replace_prompt_history(vec!["previous".into()], true);
        ui.editor.history_previous();
        if edit {
            ui.insert("edited ");
        }
        let submitted = ui.editor.take_literal();
        assert_eq!(
            submitted.literal,
            if edit { "edited previous" } else { "previous" }
        );
        ui.recover_draft();
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            ("original 雪", 3)
        );
        assert!(ui.editor.recovered.is_empty());
    }
}

#[test]
fn history_cannot_move_attachments_to_a_different_draft() {
    let mut ui = Frontend::default();
    ui.editor
        .replace_prompt_history(vec!["older".into(), "newer".into()], true);
    ui.insert("original draft");
    ui.editor.cursor = 3;
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "newer");
    ui.attach(AttachmentSource::ImageFile("fixture.png".into()));
    ui.editor.history_previous();
    ui.editor.history_next();
    ui.editor
        .replace_prompt_history(vec!["other Session".into()], false);
    assert_eq!(ui.editor.draft, "newer");
    assert_eq!(ui.editor.attachments.len(), 1);
    ui.recover_draft();
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("original draft", 3)
    );
    assert!(ui.editor.attachments.is_empty());
    ui.recover_draft();
    assert_eq!(ui.editor.draft, "newer");
    assert_eq!(ui.editor.attachments.len(), 1);
}

#[test]
fn oversized_history_preserves_the_draft_and_can_be_traversed_without_loading_it() {
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent 🦀".into(),
            cursor: 3,
            ..Editor::default()
        },
        ..Frontend::default()
    };
    ui.editor.replace_prompt_history(
        vec!["older".into(), "x".repeat(MAX_DRAFT + 1), "newer".into()],
        true,
    );
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "newer");
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "older");
    ui.editor.cursor = 2;
    let baseline = ui.editor.baseline;
    ui.editor.history_previous();
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("older", 2));
    assert_eq!(ui.editor.baseline, baseline);
    ui.editor.history_next();
    assert_eq!(ui.editor.draft, "newer");
    ui.editor.history_next();
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("unsent 🦀", 3)
    );
}

#[test]
fn returned_draft_ends_history_browsing_without_losing_unsent_input() {
    let mut ui = Frontend {
        editor: Editor {
            prompt_history: vec!["older".into()].into(),
            draft: "unsent".into(),
            cursor: 2,
            ..Editor::default()
        },
        ..Frontend::default()
    };
    ui.editor.history_previous();
    ui.return_draft(EditorDraft::at_end("returned".into()), vec![]);
    ui.editor.history_next();
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("unsent", 2));
    ui.recover_draft();
    ui.editor.history_next();
    assert_eq!(ui.editor.draft, "returned");
}

#[test]
fn submit_and_queue_handoff_discard_unsent_text_history() {
    for modifiers in [Modifiers::NONE, Modifiers::ALT] {
        let mut ui = Frontend::default();
        ui.insert("sent input");
        let action = ui.key(KeyEvent::new(KeyCode::Enter, modifiers), None, None);
        assert!(match modifiers {
            Modifiers::NONE =>
                matches!(action, Action::Submit(prompt) if prompt.literal == "sent input"),
            _ => matches!(action, Action::Queue(prompt) if prompt.literal == "sent input"),
        });
        assert!(ui.editor.draft.is_empty());
        ui.key(
            KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
            None,
            None,
        );
        assert!(
            ui.editor.draft.is_empty(),
            "handoff history resurrected sent input"
        );
        ui.insert("next input");
        ui.key(
            KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
            None,
            None,
        );
        assert_eq!(ui.editor.draft, "", "undo crossed a completed handoff");
    }
}

#[test]
fn mouse_scroll_breaks_edit_affinity_without_resetting_history_or_text() {
    let mut ui = Frontend::default();
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE),
            None,
            None
        ),
        Action::None
    ));
    ui.mouse(MouseKind::ScrollUp);
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('b'), Modifiers::NONE),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "ab");
    assert!(ui.view.is_reading());
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(
        ui.editor.draft, "a",
        "scroll must break typed-word coalescing"
    );
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "", "scroll must not reset undo history");

    for text in ["first", "second"] {
        ui.insert(text);
        ui.editor.cursor = ui.editor.draft.len();
        assert!(matches!(
            ui.key(
                KeyEvent::new(KeyCode::Char('w'), Modifiers::CONTROL),
                None,
                None
            ),
            Action::None
        ));
    }
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('y'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "second");
    ui.mouse(MouseKind::ScrollDown);
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('y'), Modifiers::ALT),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(
        ui.editor.draft, "second",
        "scroll must invalidate direct yank-pop affinity"
    );
}

#[tokio::test]
async fn session_sync_preserves_text_recovery_but_session_replacement_resets_it() {
    let mut fixture = Fixture::new();
    let mut ui = Frontend::default();
    ui.refresh_session(fixture.control.session()).unwrap();
    ui.insert("same session");
    ui.refresh_session(fixture.control.session()).unwrap();
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(
        ui.editor.draft, "",
        "same-Session sync discarded unsent edits"
    );

    ui.insert("kept across replacement");
    fixture.control.new_session().await.unwrap();
    ui.refresh_session(fixture.control.session()).unwrap();
    assert_eq!(ui.editor.draft, "kept across replacement");
    ui.key(
        KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
        None,
        None,
    );
    assert_eq!(
        ui.editor.draft, "kept across replacement",
        "Session replacement kept the old edit history"
    );
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn host_rejection_restores_exact_editor_and_images() {
    let mut fixture = Fixture::new();
    let mut ui = Frontend {
        editor: Editor {
            attachments: vec![image("coordinates")],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    let literal = "  !!shell stays literal\n";
    // No coding operation is targeted by this direct compaction ID.
    let operation = fixture
        .control
        .compact(None, EditorDraft::at_end("compact".into()))
        .unwrap();
    submit_editor(
        &mut fixture.control,
        &mut ui,
        Delivery::Steer(operation),
        EditorDraft {
            literal: literal.into(),
            cursor: 3,
        },
    );
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), (literal, 3));
    assert_note(&ui.editor.attachments[0], "coordinates");
    assert!(ui.editor.recovered.is_empty());
    assert!(ui.status.contains("not queued"));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn rejected_launch_batch_keeps_empty_attached_first_and_ordered_literal_tail() {
    let mut fixture = Fixture::new();
    let prompts = fixture.host.config_root().join("prompts");
    fs::create_dir_all(&prompts).unwrap();
    fs::write(prompts.join("check.md"), "Expanded $1").unwrap();
    fixture.control.reload_resources().await.unwrap();
    let before = fixture.control.session().view().unwrap().entries.len();
    let mut ui = Frontend {
        editor: Editor {
            attachments: vec![
                image("first image"),
                AttachmentSource::Text(ion_app::attachments::TextFile {
                    name: "frozen.md".into(),
                    text: "/check literal 🦀".into(),
                }),
            ],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    let malformed = "/check '🦀";
    interaction::submit_initial_prompts(
        &mut fixture.control,
        &mut ui,
        vec![String::new(), malformed.into(), "/help".into()],
    );
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("", 0));
    assert_note(&ui.editor.attachments[0], "first image");
    assert!(
        matches!(&ui.editor.attachments[1], AttachmentSource::Text(file) if file.text == "/check literal 🦀")
    );
    assert_eq!(
        ui.editor
            .recovered
            .iter()
            .map(|draft| draft.source.literal.as_str())
            .collect::<Vec<_>>(),
        [malformed, "/help"]
    );
    assert_eq!(ui.editor.recovered[0].source.cursor, malformed.len());
    assert!(
        ui.editor
            .recovered
            .iter()
            .all(|draft| draft.attachments.is_empty())
    );
    assert!(ui.status.contains("not queued"));
    assert!(!fixture.control.is_busy());
    assert!(matches!(fixture.control.next().await, ControlUpdate::Idle));
    assert_eq!(
        fixture.control.session().view().unwrap().entries.len(),
        before
    );
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn asynchronous_preparation_return_retains_raw_source_and_other_edits() {
    let mut fixture = Fixture::new();
    let prompts = fixture.host.config_root().join("prompts");
    fs::create_dir_all(&prompts).unwrap();
    fs::write(prompts.join("check.md"), "Expanded $1").unwrap();
    fixture.control.reload_resources().await.unwrap();
    let literal = "  /check café 🦀\n";
    let mut ui = Frontend {
        editor: Editor {
            attachments: vec![AttachmentSource::ImageFile(
                fixture.root.join("missing.png"),
            )],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    submit_editor(
        &mut fixture.control,
        &mut ui,
        Delivery::Start,
        EditorDraft {
            literal: literal.into(),
            cursor: 2,
        },
    );
    assert!(ui.editor.attachments.is_empty());
    ui.insert("typed while preparing");
    drain(&mut fixture.control, &mut ui).await;
    assert_eq!(ui.editor.draft, "typed while preparing");
    ui.recover_draft();
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), (literal, 2));
    assert!(
        matches!(&ui.editor.attachments[0], AttachmentSource::ImageFile(path) if path.ends_with("missing.png"))
    );
    // A path may cross a display-row boundary (notably with /tmp on Linux).
    let notice = ui
        .pending_history_rows(120)
        .iter()
        .map(ToString::to_string)
        .collect::<String>();
    assert!(
        notice.contains("preparation failed") && notice.contains("missing.png"),
        "{notice}"
    );
    // Recovery is passive: an empty Host stays empty until explicit resubmission.
    assert!(matches!(fixture.control.next().await, ControlUpdate::Idle));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn typed_at_signs_remain_literal_without_accepting_suggestions() {
    let root = std::env::temp_dir().join(format!("ion-literal-files-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&root).unwrap();
    for literal in [
        "nick@example.com",
        "user@host:repo",
        "Read @src/main.rs next",
        "@",
    ] {
        let mut ui = Frontend {
            cwd: root.clone(),
            ..Frontend::default()
        };
        for ch in literal.chars() {
            ui.key(
                KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE),
                None,
                None,
            );
        }
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            (literal, literal.len())
        );
        assert!(ui.pickers.active().is_none());
        // Suggestions may discover asynchronously; no unseen candidate can
        // consume this Enter or change the literal prompt.
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
            Action::Submit(text) if text.literal == literal
        ));
        ui.pickers.shutdown().await.unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn builtin_non_file_arguments_never_discover_or_replace_paths() {
    for literal in [
        "/model outside/c",
        "  /model\toutside/c",
        "/name 🦀/topic",
        "/compact inspect @src/lib.rs",
        "/login \"provider/path",
        "/model provider",
    ] {
        let mut ui = Frontend::default();
        ui.insert(literal);
        assert!(
            ui.editor
                .completion
                .file_scope(&ui.editor.draft, ui.editor.cursor, &ui.cwd, None, false)
                .is_none(),
            "non-file command argument requested filesystem I/O: {literal}"
        );
        ui.refresh_completion(None, None, false);
        ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
        assert!(!ui.pickers.has_job(), "{literal}");
        assert!(!ui.editor.completion.active(), "{literal}");
        // With no completion, Tab retains its ordinary literal editor behavior.
        let expected = format!("{literal}\t");
        assert_eq!(ui.editor.draft, expected);
        assert_eq!(ui.editor.cursor, expected.len());
        assert!(
            matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
                Action::Command(CommandInput::Editor(source))
                    if source.literal == expected && source.cursor == expected.len()),
            "Enter must dispatch the literal command: {literal}"
        );
        ui.pickers.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn ordinary_paths_complete_in_place_without_submitting() {
    let root = std::env::temp_dir().join(format!("ion-paths-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(root.join("space dir")).unwrap();
    fs::write(root.join("main.rs"), "owned fixture").unwrap();
    fs::write(root.join("space dir/main.rs"), "owned fixture").unwrap();
    for (mut literal, expected, force) in [
        ("Read m".to_owned(), "Read main.rs ".to_owned(), true),
        ("Read ./ma".to_owned(), "Read ./main.rs ".to_owned(), false),
        (
            "/file ./ma".to_owned(),
            "/file ./main.rs ".to_owned(),
            false,
        ),
        (
            "/export \"space dir/ma".to_owned(),
            "/export \"space dir/main.rs\" ".to_owned(),
            false,
        ),
        (
            "/command:review ./ma".to_owned(),
            "/command:review ./main.rs ".to_owned(),
            false,
        ),
        (
            "/review ./ma".to_owned(),
            "/review ./main.rs ".to_owned(),
            false,
        ),
        (
            format!("Read {}/ma", root.display()),
            format!("Read {}/main.rs ", root.display()),
            false,
        ),
        (
            format!("@{}/ma", root.display()),
            format!("@{}/main.rs ", root.display()),
            false,
        ),
        (
            format!("\"{}/ma", root.display()),
            format!("\"{}/main.rs\" ", root.display()),
            false,
        ),
        (
            "Read \"space dir/ma".to_owned(),
            "Read \"space dir/main.rs\" ".to_owned(),
            false,
        ),
    ] {
        let mut ui = Frontend {
            cwd: root.clone(),
            ..Frontend::default()
        };
        ui.insert(&literal);
        ui.refresh_completion(None, None, false);
        if force {
            assert!(
                !ui.editor.completion.active(),
                "ordinary prose must not open a file menu"
            );
            ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
            ui.key(
                KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE),
                None,
                None,
            );
            literal.push('a');
        }
        assert!(ui.editor.completion.wants_files(), "{literal}");
        assert_eq!(ui.editor.draft, literal);
        ui.pickers.complete().await;
        ui.refresh_completion(None, None, false);
        assert!(
            !ui.editor
                .completion
                .painted_rows(200, 6, &ui.keys)
                .is_empty(),
            "{literal}"
        );
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
            Action::None
        ));
        assert_eq!(ui.editor.draft, expected);
        ui.key(
            KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
            None,
            None,
        );
        assert_eq!(
            ui.editor.draft, literal,
            "acceptance must be one undoable edit"
        );
        ui.pickers.shutdown().await.unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn withdrawn_preparation_replaces_draft_and_invalidates_file_completion() {
    for literal in ["é queued input", "ASCII queued input"] {
        let mut fixture = Fixture::new();
        fs::write(fixture.root.join("file.rs"), "owned fixture").unwrap();
        let mut ui = Frontend {
            editor: Editor {
                attachments: vec![AttachmentSource::ImageFile(fixture.root.join("absent.png"))],
                ..Editor::default()
            },
            cwd: fixture.root.clone(),
            ..Frontend::default()
        };
        submit_editor(
            &mut fixture.control,
            &mut ui,
            Delivery::FollowUp,
            EditorDraft::at_end(literal.into()),
        );
        assert!(fixture.control.state().preparing_input);
        interaction::recover_queued_input(&mut fixture.control, &mut ui);
        ui.insert("x @");
        ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
        assert!(ui.editor.completion.active());
        assert!(ui.pickers.active().is_none());

        drain(&mut fixture.control, &mut ui).await;
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            (literal, literal.len())
        );
        assert!(
            matches!(&ui.editor.attachments[..], [AttachmentSource::ImageFile(path)] if path.ends_with("absent.png"))
        );
        assert!(
            !ui.editor.completion.active(),
            "returned input must invalidate the old draft's completion range"
        );
        while ui.pickers.has_job() {
            ui.pickers.complete().await;
        }
        assert!(
            !ui.editor.completion.active(),
            "late discovery must not reopen the old completion"
        );

        ui.recover_draft();
        assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("x @", 3));
        assert!(ui.editor.attachments.is_empty());
        assert!(
            matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None), Action::Submit(text) if text.literal == "x @")
        );
        fixture.control.shutdown().await;
        ui.pickers.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn committed_inspector_opens_without_a_resident_chat_transcript() {
    let mut fixture = Fixture::new();
    fixture
        .control
        .shell(
            "printf COMMITTED_EVIDENCE".into(),
            false,
            EditorDraft::at_end("!printf COMMITTED_EVIDENCE".into()),
        )
        .unwrap();
    drain(&mut fixture.control, &mut Frontend::default()).await;

    let mut ui = Frontend::default();
    ui.insert("unsent draft");
    assert_eq!(ui.conversation.items().count(), 0);
    evidence::open(&fixture.control, &mut ui, evidence::Select::Conversation).unwrap();
    let history = ui
        .history_view
        .as_mut()
        .expect("idle inspector must own a pager");
    assert!(history.is_archive());
    history.start(fixture.control.session(), 0, false);
    let loaded = history.complete().await;
    ui.finish_history_read(loaded);
    assert_eq!(
        ui.conversation.items().count(),
        0,
        "inspection must not hydrate chat"
    );
    let document = ui.history_view.as_ref().unwrap().page.as_ref().unwrap();
    assert!(
        matches!(document.items().collect::<Vec<_>>().as_slice(), [TranscriptItem::UserShell(shell)]
        if matches!(&shell.outcome, Some(ion_core::UserShellOutcome::Observed { output })
            if output.value["stdout"] == "COMMITTED_EVIDENCE"))
    );
    let (rows, _) = modal_rows(&mut ui, None, 100, 80);
    assert!(
        rows.iter()
            .any(|row| row.to_string().contains("printf COMMITTED_EVIDENCE"))
    );
    ui.key(KeyEvent::new(KeyCode::Esc, Modifiers::NONE), None, None);
    assert!(ui.details.is_none() && ui.history_view.is_none());
    assert_eq!(ui.editor.draft, "unsent draft");
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn settled_shell_is_reconciled_and_shutdown_errors_remain_visible() {
    let mut fixture = Fixture::new();
    fixture
        .control
        .shell(
            "printf terminal-control".into(),
            false,
            EditorDraft::at_end("  !printf terminal-control  ".into()),
        )
        .unwrap();
    let mut ui = Frontend::default();
    drain(&mut fixture.control, &mut ui).await;
    assert!(
        matches!(ui.conversation.items().collect::<Vec<_>>().as_slice(), [TranscriptItem::UserShell(shell)] if shell.command == "printf terminal-control")
    );
    fixture
        .control
        .compact(None, EditorDraft::at_end("compact".into()))
        .unwrap();
    let report = fixture.control.shutdown().await;
    let mut outcome = Err(anyhow::anyhow!("terminal output disconnected"));
    for mut update in report.updates {
        if let ControlUpdate::Settled(settlement) = &mut update {
            // Core's partial-compaction test exercises this dispatch error
            // after a committed chunk. It must not return the command source.
            settlement.outcome = OperationOutcome::Compact(Err(ion_core::AgentError::Provider(
                ion_ai::ProviderError {
                    kind: ion_ai::ProviderErrorKind::Authentication,
                    message: "credential unavailable after dispatch".into(),
                    retry_after_ms: None,
                },
            )));
        }
        activity::cleanup_update(&mut ui, &fixture.control, update, &mut outcome);
    }
    let error = format!("{:#}", outcome.unwrap_err());
    assert!(error.contains("terminal output disconnected"));
    assert!(error.contains("credential unavailable after dispatch"));
    assert!(ui.editor.recovered.is_empty());
    assert!(
        ui.editor.draft.is_empty(),
        "a settled command must not revive in the composer"
    );
}

#[tokio::test]
async fn committed_roots_publish_during_work_but_unobserved_shells_remain_mutable() {
    let mut fixture = Fixture::new();
    let started = |turn, text: &str| SessionEntry::TurnStarted {
        completion: Vec::new(),
        turn,
        input: Message::user_input(text.into(), []),
        model: ModelRef {
            provider: "fixture".into(),
            model: "fixture".into(),
        },
        request: None,
        recovery: None,
    };
    for shell in [false, true] {
        let mut view = fixture.control.session().view().unwrap();
        view.entries = vec![
            started(1, "closed"),
            SessionEntry::TurnEnded {
                turn: 1,
                reason: TurnEndReason::Cancelled,
            },
        ];
        if shell {
            view.entries.push(SessionEntry::UserShellAdmitted {
                command: "UNFINISHED_VISIBLE".into(),
                exclude_from_context: false,
            });
        } else {
            view.entries.push(started(2, "UNFINISHED_VISIBLE"));
        }
        view.context_path = (1..=view.entries.len() as u64).collect();
        let mut ui = Frontend::default();
        // Initial refresh and later reconciliation must use the same stable
        // prefix, even before anything has been physically published.
        for _ in 0..2 {
            ui.load_history(fixture.control.session(), &view);
            assert_eq!(ui.conversation.items().count(), 3);
            assert_eq!(
                ui.conversation
                    .items()
                    .filter(|item| matches!(
                        item,
                        TranscriptItem::TurnTermination {
                            turn: 1,
                            reason: ion_core::TurnTermination::Cancelled,
                            ..
                        }
                    ))
                    .count(),
                1,
                "only the recorded closure is projected, not the unfinished operation"
            );
            ui.print(Builtin::help(&KeyBindings::default()));
        }
        let pending = ui.pending_history_rows(80);
        assert!(
            pending
                .iter()
                .any(|row| row.to_string().contains("Turn 1 stopped"))
        );
        assert_eq!(
            pending
                .iter()
                .any(|row| row.to_string().contains("UNFINISHED_VISIBLE")),
            !shell
        );
        let fullscreen = ui.presenter.window(
            &ui.conversation,
            &mut block_presenter::ConversationView::default(),
            (80, u16::MAX as usize),
            false,
            false,
            &crate::tool_output::RenderOptions::new(
                ui.output_detail,
                ui.themes.theme(),
                ui.thinking_visibility,
                &ui.cwd,
            ),
        );
        assert!(
            fullscreen
                .iter()
                .any(|row| row.to_string().contains("UNFINISHED_VISIBLE"))
        );
        conversation::fixtures::publish(&mut ui.conversation);
        assert!(ui.pending_history_rows(80).is_empty());
        ui.load_history(fixture.control.session(), &view);
        assert!(ui.conversation.has_published_prefix());
        assert!(ui.pending_history_rows(80).is_empty());
    }
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn clipboard_image_keeps_typed_coordinates_and_refuses_unsupported_routes() {
    let mut fixture = Fixture::new();
    let mut loaded = ion_ai::normalize_rgba(1, 1, vec![255, 0, 0, 255]).unwrap();
    loaded.note = Some("clipboard coordinates".into());
    let prepared = prepare_clipboard(
        fixture.control.agent().model(),
        fixture.control.agent().limits().image_input,
        crate::clipboard_reader::PasteContent::Image {
            content: loaded.content.clone(),
            note: loaded.note.clone(),
        },
    )
    .unwrap();
    let mut ui = Frontend::default();
    apply_clipboard(&mut ui, prepared).unwrap();
    assert!(
        matches!(&ui.editor.attachments[..], [AttachmentSource::Image(ion_ai::LoadedImage { content, note: Some(note) })] if content == &loaded.content && note == "clipboard coordinates")
    );
    assert!(
        prepare_clipboard(
            fixture.control.agent().model(),
            false,
            crate::clipboard_reader::PasteContent::Image {
                content: loaded.content,
                note: loaded.note,
            }
        )
        .is_err()
    );
    assert_eq!(ui.editor.attachments.len(), 1);
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn context_selection_restarts_publication_without_losing_an_unsent_draft() {
    let mut fixture = Fixture::new();
    let model = fixture.control.agent().model().clone();
    let mut selected_image = ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255]).unwrap();
    selected_image.note = Some("selected tree image".into());
    let input = Message::user_input("!literal historical input".into(), [selected_image]);
    let mut view = fixture.control.session().view().unwrap();
    view.entries = vec![
        SessionEntry::TurnStarted {
            completion: Vec::new(),
            turn: 1,
            input,
            model: model.clone(),
            request: None,
            recovery: None,
        },
        SessionEntry::Assistant {
            turn: 1,
            message: Message {
                role: ion_ai::Role::Assistant,
                content: vec![Content::Text("ORIGINAL_TREE_ANSWER".into())],
                provider_replay: None,
            },
            tool_activities: Vec::new(),
            execution: ion_ai::ModelExecution {
                route: ion_ai::ModelRoute::direct(model, ion_ai::ModelRouteReason::UserRequest),
                returned_model: None,
            },
            usage: ion_ai::Usage::unknown(),
            termination: ion_ai::ResponseTermination::Completed,
        },
        SessionEntry::TurnEnded {
            turn: 1,
            reason: TurnEndReason::Completed,
        },
    ];
    view.context_path = vec![1, 2, 3];
    let mut ui = Frontend::default();
    ui.load_history(fixture.control.session(), &view);
    conversation::fixtures::publish(&mut ui.conversation);
    assert!(ui.conversation.has_published_prefix());
    assert!(ui.pending_history_rows(80).is_empty());
    ui.editor.draft = "unsent draft".into();
    ui.editor.cursor = 4;
    ui.editor.attachments = vec![image("unsent tree image")];
    view.entries
        .push(SessionEntry::ContextSelected { head_entry: 0 });
    view.context_path.clear();
    ui.load_history(fixture.control.session(), &view);
    assert!(!ui.conversation.has_published_prefix());
    assert_eq!(ui.conversation.items().count(), 0);
    assert!(
        ui.conversation
            .banner()
            .unwrap()
            .contains("files unchanged")
    );
    let _rows = ui.pending_history_rows(80);
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("unsent draft", 4)
    );
    assert_note(&ui.editor.attachments[0], "unsent tree image");
    view.entries
        .push(SessionEntry::ContextSelected { head_entry: 2 });
    view.context_path = vec![1, 2];
    ui.load_history(fixture.control.session(), &view);
    assert_eq!(
        ui.editor.draft, "unsent draft",
        "assistant selection must not overwrite an unsent draft"
    );
    assert_eq!(ui.conversation.items().count(), 2);
    fixture.control.shutdown().await;
}

#[test]
fn fork_selection_preserves_unsent_literal_input_and_typed_images() {
    let mut ui = Frontend {
        editor: Editor {
            draft: "  unsent\n".into(),
            cursor: 3,
            attachments: vec![image("unsent")],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    let mut selected = ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255]).unwrap();
    selected.note = Some("selected".into());
    ui.restore_input(Message::user_input("selected input".into(), [selected]))
        .unwrap();
    assert_eq!(ui.editor.draft, "selected input");
    assert_note(&ui.editor.attachments[0], "selected");
    ui.recover_draft();
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("  unsent\n", 3)
    );
    assert_note(&ui.editor.attachments[0], "unsent");
}

#[test]
fn operation_status_keeps_controls_and_stop_intent_visible() {
    let ui = Frontend {
        status: "Details closed".into(),
        ..Frontend::default()
    };
    for (operation, label) in [
        (OperationKind::Coding, "Working"),
        (OperationKind::Shell, "Running shell"),
        (OperationKind::Compaction, "Summarizing context"),
        (OperationKind::McpReconnect, "Reconnecting MCP"),
    ] {
        let status = visible_status(
            &ui,
            Some(ActiveOperation {
                kind: operation,
                stop_requested: false,
            }),
            100,
        )
        .unwrap();
        assert!(status.starts_with("Esc stops"));
        assert!(status.contains(label) && status.contains("Details closed"));
    }
    let status = visible_status(
        &ui,
        Some(ActiveOperation {
            kind: OperationKind::Coding,
            stop_requested: true,
        }),
        100,
    )
    .unwrap();
    assert!(status.starts_with("Cancelling turn…") && !status.contains("Esc stops"));
}

#[test]
fn disclosure_and_inspection_keys_keep_their_intent_in_every_terminal_mode() {
    use crate::{tool_output::OutputDetail, transcript_render::ThinkingVisibility};
    for (mode, dedicated_pane) in [
        (TuiMode::Inline, false),
        (TuiMode::Inline, true),
        (TuiMode::Fullscreen, false),
    ] {
        let mut ui = Frontend {
            mode,
            dedicated_pane,
            editor: Editor {
                draft: "draft 🦀\nnext".into(),
                cursor: 6,
                attachments: vec![AttachmentSource::ImageFile("attached.png".into())],
                ..Editor::default()
            },
            ..Frontend::default()
        };
        ui.view.scroll(-1);
        let expand = KeyEvent::new(KeyCode::Char('o'), Modifiers::CONTROL);
        assert!(matches!(ui.key(expand, None, None), Action::None));
        let mut repeat = expand;
        repeat.repeat = true;
        assert!(matches!(ui.key(repeat, None, None), Action::None));
        let expected = if mode == TuiMode::Inline && !dedicated_pane {
            assert_eq!(ui.input_target(), interaction::InputTarget::History);
            assert!(ui.history_view.as_ref().unwrap().is_expanded_tools());
            assert!(matches!(ui.key(expand, None, None), Action::None));
            assert!(ui.history_view.is_none());
            OutputDetail::Compact
        } else {
            assert!(ui.history_view.is_none());
            OutputDetail::Expanded
        };
        assert_eq!(ui.output_detail, expected);
        let thinking = KeyEvent::new(KeyCode::Char('t'), Modifiers::CONTROL);
        assert!(matches!(ui.key(thinking, None, None), Action::None));
        repeat = thinking;
        repeat.repeat = true;
        assert!(matches!(ui.key(repeat, None, None), Action::None));
        assert_eq!(ui.thinking_visibility, ThinkingVisibility::Visible);
        let inspect = KeyEvent::new(KeyCode::Char('o'), Modifiers::ALT);
        assert!(matches!(ui.key(inspect, None, None), Action::InspectOutput));
        assert!(ui.view.is_reading());
        assert_eq!(ui.input_target(), interaction::InputTarget::Composer);
        assert_eq!(ui.mode, mode);
        assert_eq!(ui.editor.draft, "draft 🦀\nnext");
        assert_eq!(ui.editor.cursor, 6);
        let mut repeated = inspect;
        repeated.repeat = true;
        assert!(matches!(ui.key(repeated, None, None), Action::None));
        ui.key(
            KeyEvent::new(KeyCode::Char('X'), Modifiers::NONE),
            None,
            None,
        );
        assert_eq!(ui.editor.draft, "draft X🦀\nnext");
        assert_eq!(ui.editor.cursor, 7);
        assert_eq!(ui.mode, mode);
        assert!(ui.view.is_reading());
        assert_eq!(ui.output_detail, expected);
        assert_eq!(ui.thinking_visibility, ThinkingVisibility::Visible);
        assert_eq!(ui.editor.draft, "draft X🦀\nnext");
        assert_eq!(ui.editor.cursor, 7);
        assert!(
            matches!(&ui.editor.attachments[..], [AttachmentSource::ImageFile(path)] if path == std::path::Path::new("attached.png"))
        );
    }
}

#[test]
fn output_detail_and_viewport_are_independent() {
    use crate::tool_output::OutputDetail;
    let mut ui = Frontend::default();
    for mode in [TuiMode::Inline, TuiMode::Fullscreen] {
        ui.set_tui_mode(mode).unwrap();
        ui.output_settings("expanded", ion_core::CompletionDelivery::Inbox)
            .unwrap();
        assert_eq!(ui.output_detail, OutputDetail::Expanded);
        assert_eq!(ui.mode, mode);
        ui.output_settings("compact", ion_core::CompletionDelivery::Inbox)
            .unwrap();
        assert_eq!(ui.output_detail, OutputDetail::Compact);
        assert_eq!(ui.mode, mode);
    }
}

#[test]
fn shell_syntax_and_output_settings_remain_editor_operations() {
    for (literal, excluded) in [("  !echo ok  ", false), ("  !!echo 🦀  ", true)] {
        let mut ui = Frontend {
            editor: Editor {
                draft: literal.into(),
                cursor: 1,
                ..Editor::default()
            },
            ..Frontend::default()
        };
        assert!(
            matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None), Action::Shell { exclude_from_context, source, .. } if exclude_from_context == excluded && source.literal == literal && source.cursor == 1)
        );
    }
    let mut ui = Frontend::default();
    ui.output_settings("expanded", ion_core::CompletionDelivery::Inbox)
        .unwrap();
    ui.output_settings("thinking show", ion_core::CompletionDelivery::Inbox)
        .unwrap();
    assert_eq!(ui.output_detail, crate::tool_output::OutputDetail::Expanded);
    assert_eq!(
        ui.thinking_visibility,
        crate::transcript_render::ThinkingVisibility::Visible
    );
    assert!(
        ui.output_settings("thinking sometimes", ion_core::CompletionDelivery::Inbox)
            .is_err()
    );
}

#[tokio::test]
async fn configuration_selectors_preserve_unsent_input_without_admission() {
    let mut fixture = Fixture::new();
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent 🦀".into(),
            cursor: 3,
            attachments: vec![image("attached")],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    for builtin in [
        Builtin::Settings,
        Builtin::Reasoning,
        Builtin::Login,
        Builtin::Model,
    ] {
        command::handle_builtin(&mut fixture.control, &fixture.host, &mut ui, builtin, "").unwrap();
        settle_io(&mut fixture.control, &mut ui).await;
        assert!(
            ui.pickers.active().is_some(),
            "{builtin:?} must offer choices"
        );
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Esc, Modifiers::NONE), None, None),
            Action::None
        ));
        assert!(ui.pickers.active().is_none());
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            ("unsent 🦀", 3)
        );
        assert_note(&ui.editor.attachments[0], "attached");
        assert!(fixture.control.session().view().unwrap().entries.is_empty());
        assert!(!fixture.control.is_busy());
    }
    for policy in ion_core::CompletionDelivery::ALL {
        command::handle_builtin(
            &mut fixture.control,
            &fixture.host,
            &mut ui,
            Builtin::Settings,
            &format!("completion {policy}"),
        )
        .unwrap();
        assert_eq!(fixture.control.completion_delivery(), policy);
        command::handle_builtin(
            &mut fixture.control,
            &fixture.host,
            &mut ui,
            Builtin::Settings,
            "",
        )
        .unwrap();
        assert!(
            ui.pickers
                .active()
                .unwrap()
                .items
                .iter()
                .any(
                    |item| matches!(item.value, PickerValue::CompletionDelivery(_))
                        && item.label.ends_with(policy.as_str())
                )
        );
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            ("unsent 🦀", 3)
        );
        assert_note(&ui.editor.attachments[0], "attached");
        assert!(fixture.control.session().view().unwrap().entries.is_empty());
    }
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn model_picker_scope_keeps_order_query_draft_and_visible_selection_authority() {
    let mut fixture = Fixture::new();
    for model in ["first", "second"] {
        fixture
            .host
            .models()
            .save_default(&SavedSelection {
                provider: "shortlist".into(),
                model: model.into(),
                endpoint: Some("http://127.0.0.1:1".into()),
                wire: Some(Wire::ChatCompletions),
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            })
            .unwrap();
    }
    let path = fixture.root.join("config/models.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let catalogue_first = fixture
        .host
        .models()
        .choices(fixture.host.credentials())
        .unwrap()[0]
        .selected
        .identity();
    config["scope"] = serde_json::json!([
        "shortlist/second",
        "shortlist/first",
        format!("{}/{}", catalogue_first.provider, catalogue_first.model),
        "shortlist/second"
    ]);
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let original = fs::read(&path).unwrap();
    let mut startup = picker::Pickers::default();
    startup
        .open_models(&fixture.host, None, "Choose Session model")
        .unwrap();
    assert!(
        matches!(startup.selected_value(), Some(PickerValue::Model { route: model, .. }) if model.model == "second"),
        "startup without a current route starts at the first preference, not catalogue index zero"
    );
    let current = ModelRef {
        provider: "shortlist".into(),
        model: "first".into(),
    };
    startup
        .open_models(&fixture.host, Some(&current), "Choose model")
        .unwrap();
    assert!(
        matches!(startup.selected_value(), Some(PickerValue::Model { route: model, .. }) if model == &current)
    );
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent 🦀".into(),
            cursor: 3,
            attachments: vec![image("attached")],
            ..Editor::default()
        },
        ..Frontend::default()
    };
    command::handle_builtin(
        &mut fixture.control,
        &fixture.host,
        &mut ui,
        Builtin::Model,
        "",
    )
    .unwrap();
    settle_io(&mut fixture.control, &mut ui).await;
    let (rows, _) = painted_dock_rows(&mut ui, None, 120, 20);
    let text = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Choose model · scoped · 4 match(es)"),
        "{text}"
    );
    assert!(text.find("shortlist/second").unwrap() < text.find("shortlist/first").unwrap());
    assert!(text.find("deepseek/deepseek-flash").unwrap() < text.find("ChatGPT plan").unwrap());
    assert!(text.contains("custom · no key needed"), "{text}");
    assert!(
        !text.contains("fixture/fixture"),
        "out-of-scope current model must not widen the list"
    );
    ui.key(KeyEvent::new(KeyCode::Down, Modifiers::NONE), None, None);
    assert!(
        matches!(ui.pickers.selected_value(), Some(PickerValue::Model { route: model, .. }) if model.model == "first")
    );
    painted_dock_rows(&mut ui, None, 120, 20);
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    assert!(
        matches!(ui.pickers.selected_value(), Some(PickerValue::Model { route: model, .. }) if model.model == "first")
    );
    assert!(
        matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
            Action::None
        ),
        "scope switching revokes old paint even when the same identity survives"
    );
    ui.pickers.insert("fixture/");
    painted_dock_rows(&mut ui, None, 120, 20);
    assert!(
        matches!(ui.pickers.selected_value(), Some(PickerValue::Model { route: model, .. }) if model.provider == "fixture")
    );
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    assert_eq!(ui.pickers.active().unwrap().query, "fixture/");
    let (rows, _) = painted_dock_rows(&mut ui, None, 120, 20);
    assert!(
        rows.iter()
            .any(|row| row.to_string().contains("0 match(es)"))
    );
    assert!(
        matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
            Action::None
        ),
        "empty scoped search must not select an outside route"
    );
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    assert_eq!(ui.pickers.active().unwrap().query, "fixture/");
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
        Action::None
    ));
    painted_dock_rows(&mut ui, None, 120, 20);
    assert!(
        matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
        Action::Pick(PickerValue::Model { route: model, .. }) if model.provider == "fixture")
    );
    assert!(ui.pickers.active().is_none());
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("unsent 🦀", 3)
    );
    assert_note(&ui.editor.attachments[0], "attached");
    assert_eq!(fs::read(path).unwrap(), original);
    assert!(fixture.control.session().view().unwrap().entries.is_empty());
    assert_eq!(fixture.control.agent().model().provider, "fixture");
    fixture.control.shutdown().await;
}

#[test]
fn settings_cycle_only_rendered_choices_and_keep_search_and_draft() {
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent 🦀".into(),
            cursor: 3,
            ..Editor::default()
        },
        thinking_visibility: crate::transcript_render::ThinkingVisibility::Visible,
        ..Frontend::default()
    };
    ui.output_settings("", ion_core::CompletionDelivery::Inbox)
        .unwrap();
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
        Action::None
    ));
    for code in [KeyCode::Char(' '), KeyCode::Enter] {
        painted_dock_rows(&mut ui, None, 100, 20);
        let Action::Pick(PickerValue::Setting(setting)) =
            ui.key(KeyEvent::new(code, Modifiers::NONE), None, None)
        else {
            panic!("rendered settings can cycle");
        };
        ui.apply_setting(setting).unwrap();
        ui.open_settings(ion_core::CompletionDelivery::Inbox);
        assert!(ui.pickers.active().is_some());
        assert!(
            matches!(
                ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
                Action::None
            ),
            "updated choices require another render"
        );
    }
    assert_eq!(ui.output_detail, crate::tool_output::OutputDetail::Compact);
    ui.pickers.insert("Thinking");
    painted_dock_rows(&mut ui, None, 100, 20);
    let Action::Pick(PickerValue::Setting(setting)) =
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None)
    else {
        panic!("filtered setting is selectable");
    };
    ui.apply_setting(setting).unwrap();
    ui.open_settings(ion_core::CompletionDelivery::Inbox);
    assert_eq!(ui.pickers.active().unwrap().query, "Thinking");
    assert_eq!(
        ui.thinking_visibility,
        crate::transcript_render::ThinkingVisibility::Hidden
    );
    ui.pickers.close();
    ui.open_settings(ion_core::CompletionDelivery::Inbox);
    ui.pickers.insert("Managed-work");
    painted_dock_rows(&mut ui, None, 100, 20);
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
        Action::Pick(PickerValue::CompletionDelivery(
            ion_core::CompletionDelivery::Continue
        ))
    ));
    assert_eq!(ui.pickers.active().unwrap().query, "Managed-work");
    ui.open_settings(ion_core::CompletionDelivery::Continue);
    assert!(
        matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
            Action::None
        ),
        "a changed Host policy choice requires another paint"
    );
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("unsent 🦀", 3)
    );
}

#[tokio::test]
async fn reasoning_choices_use_adapter_support_and_preselect_current() {
    let mut fixture = Fixture::new();
    let cases = [
        (
            Wire::ChatCompletions,
            "model",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Off,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
            ],
        ),
        (
            Wire::LlamaCppNoThinking,
            "model",
            vec![ion_ai::Reasoning::ProviderDefault, ion_ai::Reasoning::Off],
        ),
        (
            Wire::OpenAiResponses,
            "gpt-6.2-sol",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
                ion_ai::Reasoning::XHigh,
                ion_ai::Reasoning::Max,
            ],
        ),
        (
            Wire::OpenAiResponses,
            "gpt-5.4-mini",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Off,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
                ion_ai::Reasoning::XHigh,
            ],
        ),
        (
            Wire::AnthropicMessages,
            "model",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Off,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
            ],
        ),
        (
            Wire::AnthropicMessages,
            "claude-sonnet-5-5",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
                ion_ai::Reasoning::XHigh,
                ion_ai::Reasoning::Max,
            ],
        ),
        (
            Wire::AnthropicMessages,
            "claude-haiku-5-5",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Off,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
                ion_ai::Reasoning::XHigh,
                ion_ai::Reasoning::Max,
            ],
        ),
        (
            Wire::AnthropicMessages,
            "claude-opus-4-6",
            vec![
                ion_ai::Reasoning::ProviderDefault,
                ion_ai::Reasoning::Off,
                ion_ai::Reasoning::Low,
                ion_ai::Reasoning::Medium,
                ion_ai::Reasoning::High,
                ion_ai::Reasoning::Max,
            ],
        ),
    ];
    let gemini = [
        ("gemini-4-neon", 5),
        ("gemini-4-hydrogen", 5),
        ("gemini-4-carbon", 4),
        ("gemini-4-argon", 4),
        ("gemini-3.8-flash", 4),
        ("gemini-3.7-flash", 4),
        ("gemini-3.6-flash", 4),
        ("gemini-3.5-flash", 4),
        ("gemini-3.5-flash-lite", 4),
        ("gemini-4-neon-custom", 1),
    ]
    .map(|(model, count)| {
        use ion_ai::Reasoning::{High, Low, Medium, ProviderDefault, XHigh};

        let levels = [ProviderDefault, Low, Medium, High, XHigh];
        (Wire::GeminiGenerateContent, model, levels[..count].to_vec())
    });
    for (wire, model_name, expected) in cases.into_iter().chain(gemini) {
        fixture
            .control
            .select_reasoning(ion_ai::Reasoning::ProviderDefault)
            .await
            .unwrap();
        let selected = fixture
            .host
            .models()
            .save_default(&SavedSelection {
                provider: "effort".into(),
                model: model_name.into(),
                endpoint: Some("http://127.0.0.1:1".into()),
                wire: Some(wire),
                api_key_env: None,
                gateway: Default::default(),
                context_window_tokens: None,
                max_output_tokens: None,
                image_input: false,
            })
            .unwrap();
        fixture
            .control
            .select_model(selected.identity())
            .await
            .unwrap();
        let current = *expected.last().unwrap();
        fixture.control.select_reasoning(current).await.unwrap();
        let before = fixture.control.session().view().unwrap().entries.len();
        let picker = Picker::reasoning_for(fixture.control.agent(), current, None).unwrap();
        let actual: Vec<_> = picker
            .items
            .iter()
            .map(|item| match item.value {
                PickerValue::Reasoning(value) => value,
                _ => panic!("only reasoning choices"),
            })
            .collect();
        assert_eq!(actual, expected, "{model_name}");
        for (index, level) in expected.iter().enumerate() {
            let next = (expected.len() > 1).then(|| expected[(index + 1) % expected.len()]);
            assert_eq!(
                configuration::next_reasoning(fixture.control.agent(), *level).unwrap(),
                next,
                "{model_name} {level}"
            );
        }
        assert!(
            matches!(picker.items[picker.selected].value, PickerValue::Reasoning(value) if value == current)
        );
        assert!(picker.items[picker.selected].label.contains("current"));
        assert_eq!(
            fixture.control.session().view().unwrap().entries.len(),
            before
        );
        assert_eq!(fixture.control.session().reasoning().unwrap(), current);
    }
    let mut pickers = picker::Pickers::default();
    pickers
        .open_models(
            &fixture.host,
            Some(fixture.control.agent().model()),
            "Choose model",
        )
        .unwrap();
    let picker = pickers.active().unwrap();
    assert!(
        matches!(&picker.items[picker.selected].value, PickerValue::Model { route: value, .. } if value == fixture.control.agent().model())
    );
    fixture.control.shutdown().await;
}

#[test]
fn question_block_status_requires_the_real_modal_and_clears() {
    let mut program = ProgramStatusState::default();
    program.settle(ProgramStatus::Done);
    assert_eq!(program.status(false), ProgramStatus::Done);
    program.blocked_question = true;
    assert_eq!(program.status(true), ProgramStatus::BlockedQuestion);
    program.blocked_auth = true;
    assert_eq!(program.status(true), ProgramStatus::BlockedAuth);
    program.blocked_auth = false;
    program.blocked_question = false;
    program.blocked_refresh = true;
    assert_eq!(program.status(false), ProgramStatus::Error);
    program.blocked_refresh = false;
    assert_eq!(program.status(false), ProgramStatus::Done);
}

#[test]
fn question_modal_preserves_composer_draft_images_and_defers_to_other_views() {
    let request = ion_app::QuestionRequestId(uuid::Uuid::now_v7());
    let questions = vec![ion_app::Question {
        question: "Continue?".into(),
        header: None,
        multi_select: false,
        options: vec![
            ion_app::QuestionOption {
                label: "Yes".into(),
                description: None,
                preview: None,
            },
            ion_app::QuestionOption {
                label: "No".into(),
                description: None,
                preview: None,
            },
        ],
    }];
    let mut ui = Frontend {
        editor: Editor {
            draft: "literal draft".into(),
            cursor: "literal draft".len(),
            attachments: vec![AttachmentSource::ImageFile(PathBuf::from("missing.png"))],
            ..Editor::default()
        },
        question: Some(QuestionModal::new(request, questions)),
        ..Frontend::default()
    };
    assert!(ui.question_owns_input());
    let question = ui.question.as_mut().unwrap();
    question.key(
        KeyEvent::new(KeyCode::Down, Modifiers::NONE),
        &KeyBindings::default(),
    );
    question.painted_render(
        80,
        24,
        &KeyBindings::default(),
        &crate::presentation_style::Theme::default(),
    );
    assert!(matches!(
        question.key(
            KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
            &KeyBindings::default(),
        ),
        QuestionAction::Answer(_, _)
    ));
    assert_eq!(ui.editor.draft, "literal draft");
    assert_eq!(ui.editor.cursor, "literal draft".len());
    assert_eq!(ui.editor.attachments.len(), 1);
    ui.pickers.open(Picker {
        title: "Existing view",
        query: String::new(),
        selected: 0,
        items: Vec::new(),
    });
    assert!(!ui.question_owns_input());
}
