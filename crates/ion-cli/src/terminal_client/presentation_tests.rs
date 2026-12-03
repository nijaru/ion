use super::picker::PickerItem;
use super::*;
use ion_ai::ModelRef;
use ion_core::{
    ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind, ToolOccurrence,
    ToolResultProjection, TranscriptActivity, TranscriptActivityIdentity, TranscriptMessage,
    TranscriptPart, TranscriptProjection, TranscriptSource,
};

#[test]
fn context_estimates_are_separate_from_historical_usage_and_explain_limits() {
    use ion_core::{ContextCapacity, ContextEstimateBasis, ContextReport};
    let mut report = ContextReport {
        model: ModelRef {
            provider: "new\nprovider".into(),
            model: "current".into(),
        },
        revision: 17,
        turn: Some(12),
        context_window_tokens: Some(32_768),
        estimated_input_tokens: 1_234,
        basis: ContextEstimateBasis::BytesFallback,
        retained_request_bytes: 6_000,
        max_request_bytes: 10_000,
        capacity: ContextCapacity::Available {
            max_output_tokens: 4_096,
        },
    };
    let cold = context_report(&Ok(report.clone()));
    assert!(cold.contains("new provider/current · entry 17 · turn 12 active"));
    assert!(cold.contains("~1234 input tokens (cold, byte-based) · window 32768 tokens"));
    assert!(cold.contains("Output budget: ≤4096 tokens"));
    assert!(cold.contains("6000/10000 bytes (planning, not wire)"));
    assert!(cold.contains("excludes draft/queued input"));
    assert!(cold.contains("Not an in-flight budget"));
    report.basis = ContextEstimateBasis::Calibrated;
    report.context_window_tokens = None;
    assert!(context_report(&Ok(report.clone())).contains("(calibrated) · window unknown tokens"));
    for (capacity, reason) in [
        (ContextCapacity::RequestBytesExceeded, "exceeds byte limit"),
        (
            ContextCapacity::ContextWindowExhausted,
            "fills context window",
        ),
        (ContextCapacity::OutputDisabled, "output ceiling is zero"),
    ] {
        report.capacity = capacity;
        let text = context_report(&Ok(report.clone()));
        assert!(text.contains(reason));
        assert!(!text.contains("Output budget: ≤"));
    }
    assert!(
        context_report(&Err(ion_core::AgentError::ImagesUnsupported))
            .starts_with("Context estimate unavailable:")
    );
}

fn history_with_tools(mut activities: Vec<TranscriptActivity>) -> TranscriptProjection {
    for (ordinal, activity) in activities.iter_mut().enumerate() {
        let parent = ToolOccurrence {
            assistant_entry: 2,
            ordinal,
        };
        activity.identity = TranscriptActivityIdentity::Tool(parent);
        for (child, activity) in activity.children.iter_mut().enumerate() {
            activity.identity = TranscriptActivityIdentity::Child { parent, child };
        }
    }
    TranscriptProjection {
        items: vec![
            TranscriptItem::Assistant(TranscriptMessage {
                source: Some(TranscriptSource { entry: 1, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text("LAST_ASSISTANT_ANSWER".into())],
            }),
            TranscriptItem::ActivityGroup(ActivityGroup {
                thinking: Vec::new(),
                source: TranscriptSource { entry: 2, part: 0 },
                turn: 1,
                open: false,
                activities,
            }),
        ],
    }
}

fn tool(call_id: &str, result: Option<ActivityResult>) -> TranscriptActivity {
    TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(ToolOccurrence {
            assistant_entry: 2,
            ordinal: 0,
        }),
        call_id: call_id.into(),
        name: "edit".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Edit,
            subject: Some("src/lib.rs".into()),
        },
        arguments: serde_json::json!({"path": "src/lib.rs"}),
        state: ActivityState::Completed,
        result,
        children: Vec::new(),
        child_progress: None,
    }
}

fn published_ui() -> Frontend {
    let mut ui = Frontend {
        conversation: conversation::fixtures::document(TranscriptProjection {
            items: vec![TranscriptItem::User(TranscriptMessage {
                source: Some(TranscriptSource { entry: 1, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text("already published".into())],
            })],
        }),
        ..Frontend::default()
    };
    conversation::fixtures::publish(&mut ui.conversation);
    ui
}

#[test]
fn workspace_file_labels_keep_targets_visible_without_rewriting_evidence() {
    let cwd = PathBuf::from("/private/long-parent/another-long-parent/qualification/workspace");
    let path = cwd.join("src/café.rs").to_string_lossy().into_owned();
    let mut failed = tool(
        "failed-edit",
        Some(ActivityResult {
            projection: Some(ToolResultProjection::Observed),
            value: serde_json::json!({"error": "guard rejected", "path": path}),
            image_mime_types: Vec::new(),
            artifacts: Vec::new(),
            is_error: true,
        }),
    );
    failed.state = ActivityState::Failed;
    failed.activity.subject = Some(path.clone());
    failed.arguments = serde_json::json!({"path": path});
    let mut read = tool(
        "read",
        Some(ActivityResult {
            projection: Some(ToolResultProjection::Observed),
            value: serde_json::json!({"content": "SOURCE"}),
            image_mime_types: Vec::new(),
            artifacts: Vec::new(),
            is_error: false,
        }),
    );
    read.activity.kind = ToolActivityKind::Read;
    read.activity.subject = Some(cwd.join("tests/check.rs").to_string_lossy().into_owned());
    let mut history = history_with_tools(vec![failed, read]);
    history.items.remove(0);
    let mut ui = Frontend {
        cwd,
        conversation: conversation::fixtures::document(history),
        ..Frontend::default()
    };
    let rendered = ui
        .pending_history_rows(80)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Edit failed src/café.rs"), "{rendered}");
    assert!(rendered.contains("Read tests/check.rs"), "{rendered}");
    // Directory is a layout input even when the document and width do not change.
    ui.cwd.pop();
    let relocated = ui
        .pending_history_rows(80)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        relocated.contains("Edit failed workspace/src/café.rs"),
        "{relocated}"
    );
    ui.open_details(Some(1));
    let (details, _) = modal_rows(&mut ui, None, 160, 80);
    let exact = details
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        exact.contains(&path),
        "Details must retain the absolute recorded path: {exact}"
    );
}

#[test]
fn transcript_details_cannot_scroll_past_either_end() {
    let mut ui = Frontend {
        conversation: conversation::fixtures::document(TranscriptProjection {
            items: vec![TranscriptItem::Assistant(TranscriptMessage {
                source: Some(TranscriptSource { entry: 1, part: 0 }),
                turn: Some(1),
                steering: false,
                parts: vec![TranscriptPart::Text(
                    (0..80).map(|index| format!("ROW_{index:02}\n")).collect(),
                )],
            })],
        }),
        ..Frontend::default()
    };
    ui.open_details(None);
    let (tail, _) = modal_rows(&mut ui, None, 80, 12);
    assert!(tail.iter().any(|row| row.to_string() == "ROW_79"));

    for _ in 0..100 {
        ui.mouse(MouseKind::ScrollUp);
    }
    let (top, _) = modal_rows(&mut ui, None, 80, 12);
    assert!(top[0].to_string().starts_with("Conversation · entries"));
    assert!(top[8].to_string().starts_with("ROW_"));
    // Wheel and keyboard share the same bounds, even after a taller resize.
    for _ in 0..100 {
        ui.details
            .as_mut()
            .unwrap()
            .view
            .navigate(KeyAction::PageUp);
    }
    let (taller, _) = modal_rows(&mut ui, None, 80, 30);
    assert!(taller[0].to_string().starts_with("Conversation · entries"));
    assert!(taller[26].to_string().starts_with("ROW_"));

    for _ in 0..100 {
        ui.mouse(MouseKind::ScrollDown);
        ui.details
            .as_mut()
            .unwrap()
            .view
            .navigate(KeyAction::PageDown);
    }
    let (end, _) = modal_rows(&mut ui, None, 80, 12);
    assert_eq!(tail, end);
}

#[test]
fn selected_tool_copy_is_unwrapped_recorded_evidence_and_keeps_inspector_state() {
    let long_line = format!("+{}", "x".repeat(240));
    let diff =
        format!("--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-old\tvalue\n{long_line}\u{1b}[2J\n");
    let mut activity = tool(
        "edit-call",
        Some(ActivityResult {
            projection: Some(ToolResultProjection::RequestLimitExceeded),
            value: serde_json::json!({
                "path": "src/lib.rs",
                "diff": {"text": diff, "truncated": true}
            }),
            image_mime_types: vec!["image/png".into()],
            artifacts: Vec::new(),
            is_error: false,
        }),
    );
    activity.children.push(TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(ToolOccurrence {
            assistant_entry: 2,
            ordinal: 0,
        }),
        call_id: "child-call".into(),
        name: "read".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Read,
            subject: Some("src/child.rs".into()),
        },
        arguments: serde_json::json!({"path": "src/child.rs"}),
        state: ActivityState::Completed,
        result: Some(ActivityResult {
            projection: Some(ToolResultProjection::Observed),
            value: serde_json::json!({"stdout": "CHILD_RESULT"}),
            image_mime_types: vec!["image/jpeg".into()],
            artifacts: Vec::new(),
            is_error: false,
        }),
        children: Vec::new(),
        child_progress: None,
    });
    let history = history_with_tools(vec![activity, tool("other-call", None)]);
    let mut ui = Frontend {
        editor: Editor {
            draft: "unsent 🦀 draft".into(),
            cursor: "unsent ".len(),
            attachments: vec![
                ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255])
                    .unwrap()
                    .into(),
            ],
            ..Editor::default()
        },
        status: "inspector ready".into(),
        ..Frontend::default()
    };
    ui.conversation = conversation::fixtures::document(history);
    ui.open_details(Some(1));
    let view = &mut ui.details.as_mut().unwrap().view;
    view.prepare(ui.conversation.items(), &[], ui.conversation.revision(), 13);
    let narrow = view.copy_evidence().unwrap().1.to_owned();
    view.prepare(
        ui.conversation.items(),
        &[],
        ui.conversation.revision(),
        200,
    );
    let wide = view.copy_evidence().unwrap().1.to_owned();
    view.window(10);
    view.scroll_by(-4);
    let inspected = view.window(10).to_vec();

    assert_eq!(narrow, wide);
    assert!(wide.contains("Tool 1: edit"));
    assert!(wide.contains("Call ID: edit-call"));
    assert!(wide.contains("Arguments"));
    assert!(wide.contains("Result not shared with model: exceeds request limit"));
    assert!(wide.contains("Recorded edit diff · capture truncated"));
    assert!(wide.contains(&long_line));
    assert!(wide.contains('\t') && wide.contains("\u{1b}[2J"));
    assert!(wide.contains("Child activity · not included in model context"));
    assert!(wide.contains("Tool 1.1: read"));
    assert!(wide.contains("Call ID: child-call"));
    assert!(wide.contains("CHILD_RESULT"));
    assert!(wide.contains("[image: image/png]") && wide.contains("[image: image/jpeg]"));
    assert!(!wide.contains("LAST_ASSISTANT_ANSWER"));
    assert!(!wide.contains("Call ID: other-call"));

    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('x'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::CopyDetail
    ));
    assert!(ui.details.is_some());
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("unsent 🦀 draft", "unsent ".len())
    );
    assert_eq!(ui.editor.attachments.len(), 1);
    assert_eq!(ui.conversation.items().count(), 2);
    assert_eq!(ui.status, "inspector ready");
    let view = &mut ui.details.as_mut().unwrap().view;
    assert_eq!(view.window(10), inspected);
    assert_eq!(view.copy_evidence().unwrap().1, wide);
}

#[test]
fn conversation_ctrl_x_does_not_copy_an_assistant_answer() {
    let mut ui = Frontend {
        status: "inspector ready".into(),
        ..Frontend::default()
    };
    ui.conversation =
        conversation::fixtures::document(history_with_tools(vec![tool("edit-call", None)]));
    ui.open_details(None);
    ui.details.as_mut().unwrap().view.prepare(
        ui.conversation.items(),
        &[],
        ui.conversation.revision(),
        80,
    );

    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('x'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::None
    ));
    assert!(ui.details.is_some());
    assert!(ui.details.as_ref().unwrap().view.copy_evidence().is_none());
    assert_eq!(ui.status, "No selected tool evidence; open /tool N to copy");
}

#[test]
fn selected_tool_without_a_result_copies_its_recorded_absence() {
    let mut ui = Frontend {
        conversation: conversation::fixtures::document(history_with_tools(vec![tool(
            "pending-call",
            None,
        )])),
        ..Frontend::default()
    };
    ui.open_details(Some(1));
    ui.details.as_mut().unwrap().view.prepare(
        ui.conversation.items(),
        &[],
        ui.conversation.revision(),
        80,
    );

    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('x'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::CopyDetail
    ));
    let evidence = ui.details.as_ref().unwrap().view.copy_evidence().unwrap().1;
    assert!(evidence.contains("Call ID: pending-call"));
    assert!(evidence.contains("[no committed result]"));
}

#[test]
fn consecutive_notes_are_coalesced_without_hiding_distinct_messages() {
    let mut ui = Frontend::default();
    ui.note("same".into());
    ui.note("same".into());
    let text = |ui: &mut Frontend| {
        ui.pending_history_rows(80)
            .iter()
            .map(ToString::to_string)
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>()
    };
    assert_eq!(text(&mut ui), ["same"]);
    ui.note("different".into());
    ui.note("same".into());
    assert_eq!(text(&mut ui), ["same", "different", "same"]);
}

#[test]
fn local_output_keeps_history_order_across_publication_and_reflow() {
    let item = |turn, text: &str| {
        TranscriptItem::User(ion_core::TranscriptMessage {
            source: Some(TranscriptSource {
                entry: turn * 2 - 1,
                part: 0,
            }),
            turn: Some(turn),
            steering: false,
            parts: vec![ion_core::TranscriptPart::Text(text.into())],
        })
    };
    let mut ui = Frontend::default();
    ui.print("before".into());
    conversation::fixtures::append(&mut ui.conversation, item(1, "first"));
    ui.print("middle".into());
    let first = ui
        .pending_history_rows(24)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(first.find("before").unwrap() < first.find("first").unwrap());
    assert!(first.find("first").unwrap() < first.find("middle").unwrap());
    conversation::fixtures::publish(&mut ui.conversation);
    conversation::fixtures::append(&mut ui.conversation, item(2, "second"));
    ui.print("after".into());
    // More than the former 16-entry chrome cap must not drop unpublished output.
    for index in 0..17 {
        ui.note(format!("diag {index}"));
    }
    let pending = ui
        .pending_history_rows(24)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !pending.contains("before") && !pending.contains("first") && !pending.contains("middle")
    );
    for text in ["second", "after", "diag 0", "diag 16"] {
        assert!(pending.contains(text));
    }
    conversation::fixtures::publish(&mut ui.conversation);
    assert!(ui.pending_history_rows(24).is_empty());
    // Fullscreen uses the same source order, including already-published output.
    for width in [8, 80] {
        let rows = ui.presenter.window(
            &ui.conversation,
            &mut block_presenter::ConversationView::default(),
            (width, u16::MAX as usize),
            false,
            false,
            &crate::tool_output::RenderOptions::new(
                ui.output_detail,
                ui.themes.theme(),
                ui.thinking_visibility,
                &ui.cwd,
            ),
        );
        assert!(rows.iter().all(|row| row.width() <= width));
        let text = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let positions =
            ["before", "first", "middle", "second", "after"].map(|key| text.find(key).unwrap());
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    }
}

#[test]
fn short_session_labels_preserve_ascii_and_utf8() {
    for (id, label) in [
        ("", ""),
        ("short", "short"),
        ("0123456789abcdef", "0123456789ab"),
        ("01234567890🦀", "01234567890🦀"),
        ("01234567890🦀tail", "01234567890🦀"),
        ("🦀é", "🦀é"),
    ] {
        assert_eq!(super::short_session_id(id), label);
    }
}

#[test]
fn editor_line_shortcuts_keep_other_lines_and_graphemes_intact() {
    for (draft, cursor, code, expected, expected_cursor) in [
        (
            "first\ncafé 👩‍💻 tail",
            "first\ncafé 👩‍💻".len(),
            'u',
            "first\n tail",
            6,
        ),
        (
            "first\ncafé 👩‍💻 tail",
            "first\ncafé".len(),
            'k',
            "first\ncafé",
            "first\ncafé".len(),
        ),
        ("first\nsecond", 6, 'u', "firstsecond", 5),
        ("first\nsecond", 5, 'k', "firstsecond", 5),
        ("café 👩‍💻", "café 👩‍💻".len(), 'w', "café ", "café ".len()),
        ("first\nsecond", 8, 'a', "first\nsecond", 6),
        ("first\nsecond", 2, 'e', "first\nsecond", 5),
    ] {
        let mut ui = Frontend {
            editor: Editor {
                draft: draft.into(),
                cursor,
                ..Editor::default()
            },
            ..Frontend::default()
        };
        assert!(matches!(
            ui.key(
                KeyEvent::new(KeyCode::Char(code), Modifiers::CONTROL),
                None,
                None
            ),
            Action::None
        ));
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            (expected, expected_cursor),
            "Ctrl-{code}"
        );
    }
}

#[test]
fn reopen_publishes_every_selected_turn_and_shell_once() {
    let turns = (1..=9)
        .map(|turn| {
            TranscriptItem::User(ion_core::TranscriptMessage {
                source: Some(TranscriptSource {
                    entry: turn,
                    part: 0,
                }),
                turn: Some(turn),
                steering: false,
                parts: vec![ion_core::TranscriptPart::Text(format!("turn-{turn}"))],
            })
        })
        .collect::<Vec<_>>();
    let commands = (1..=40)
        .map(|entry| {
            TranscriptItem::UserShell(ion_core::UserShellActivity {
                source: TranscriptSource { entry, part: 0 },
                command: format!("echo {entry}"),
                outcome: Some(ion_core::UserShellOutcome::Observed {
                    output: ion_core::ToolOutput::success(serde_json::Value::Null),
                }),
                exclude_from_context: false,
            })
        })
        .collect::<Vec<_>>();
    for items in [turns, commands] {
        let mut conversation = conversation::Conversation::default();
        let path = std::path::Path::new("fixture.session");
        let prepare = || {
            conversation::Prepared::committed(
                ion_core::TranscriptProjection {
                    items: items.clone(),
                },
                uuid::Uuid::nil(),
                0,
                items.len() as u64,
                None,
                None,
            )
        };
        conversation.reconcile_prepared(Some(path), prepare());
        let pending = conversation.segments(conversation::Rows::Pending);
        assert_eq!(pending.len(), items.len());
        for (segment, expected) in pending.iter().zip(&items) {
            assert!(matches!(segment, conversation::Segment::Item(item) if *item == expected));
        }
        conversation::fixtures::publish(&mut conversation);
        conversation.reconcile_prepared(Some(path), prepare());
        assert!(
            conversation
                .segments(conversation::Rows::Pending)
                .is_empty()
        );
    }
}

#[test]
fn display_replaces_terminal_controls() {
    let mut rows = Vec::new();
    push_wrapped(&mut rows, "safe\u{1b}[31m", 30);
    assert_eq!(rows, vec!["safe�[31m"]);
}
#[test]
fn alt_enter_queues_a_followup_without_discarding_the_editor() {
    let mut ui = Frontend::default();
    ui.insert("follow up");
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::ALT), None, None),
        Action::Queue(prompt) if prompt.literal == "follow up"
    ));
    assert!(ui.editor.draft.is_empty());
}

#[test]
fn prompt_history_collapses_adjacent_duplicates_without_trimming() {
    let mut ui = Frontend::default();
    ui.editor.replace_prompt_history(
        vec![
            "retry".into(),
            " retry".into(),
            "retry".into(),
            "retry".into(),
            String::new(),
        ],
        true,
    );
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "retry");
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, " retry");
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "retry");
}

#[test]
fn history_refresh_preserves_browsed_draft_and_cursor() {
    let mut ui = Frontend {
        editor: Editor {
            prompt_history: vec!["older".into()].into(),
            draft: "unsent 🦀 draft".into(),
            cursor: "unsent ".len(),
            ..Editor::default()
        },
        ..Frontend::default()
    };
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "older");
    // A sliding recall window can evict the prompt being browsed. Finish
    // navigating the original window before exposing the new one.
    ui.editor
        .replace_prompt_history(vec!["newly committed".into()], true);
    assert_eq!(ui.editor.draft, "older");
    ui.editor.history_next();
    assert_eq!(ui.editor.draft, "unsent 🦀 draft");
    assert_eq!(ui.editor.cursor, "unsent ".len());
    ui.editor.history_previous();
    assert_eq!(ui.editor.draft, "newly committed");
    ui.editor
        .replace_prompt_history(vec!["different session".into()], false);
    assert_eq!(ui.editor.draft, "unsent 🦀 draft");
    assert_eq!(ui.editor.cursor, "unsent ".len());
}

#[test]
fn clipboard_paths_are_quoted_for_shell_and_reject_controls() {
    let paths = vec![PathBuf::from("/tmp/a b.png"), PathBuf::from("/tmp/code.rs")];
    assert_eq!(
        clipboard_paths(&paths, false).unwrap(),
        "/tmp/a b.png\n/tmp/code.rs"
    );
    assert_eq!(
        clipboard_paths(&paths, true).unwrap(),
        "'/tmp/a b.png' /tmp/code.rs"
    );
    assert!(clipboard_paths(&[PathBuf::from("/tmp/bad\nname")], false).is_err());
    let mut ui = Frontend::default();
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL),
            None,
            None
        ),
        Action::PasteClipboard
    ));
}

#[tokio::test]
async fn clipboard_exit_joins_cancelled_work_without_applying_input() {
    let stop = CancellationToken::new();
    let reader_stop = stop.clone();
    let (settled, mut observed) = tokio::sync::oneshot::channel();
    let mut ui = Frontend {
        editor: Editor {
            draft: "retained draft".into(),
            ..Editor::default()
        },
        clipboard_job: Some(ClipboardJob {
            stop,
            task: tokio::spawn(async move {
                reader_stop.cancelled().await;
                settled.send(()).unwrap();
                Ok(Some(PreparedPaste::Text("unadmitted paste".into())))
            }),
        }),
        ..Frontend::default()
    };
    cancel_clipboard_paste(&mut ui).await.unwrap();
    assert!(observed.try_recv().is_ok());
    assert!(ui.clipboard_job.is_none());
    assert_eq!(ui.editor.draft, "retained draft");
}

#[tokio::test]
async fn clipboard_cancel_is_immediate_without_applying_input_or_clearing_the_draft() {
    for key in [
        KeyEvent::new(KeyCode::Esc, Modifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL),
    ] {
        let mut fixture = tests::Fixture::new();
        fixture
            .control
            .compact(None, EditorDraft::at_end(String::new()))
            .unwrap();
        let target = fixture.control.stop_target().unwrap();
        let stop = CancellationToken::new();
        let reader_stop = stop.clone();
        let mut ui = Frontend {
            clipboard_job: Some(ClipboardJob {
                stop: stop.clone(),
                task: tokio::spawn(async move {
                    reader_stop.cancelled().await;
                    Ok(Some(PreparedPaste::Text("unadmitted paste".into())))
                }),
            }),
            ..Frontend::default()
        };
        ui.insert("keep 🦀");
        ui.editor.cursor = "keep ".len();
        ui.attach(AttachmentSource::ImageFile("retained.png".into()));
        let repeat = KeyEvent {
            repeat: true,
            ..key
        };
        assert!(matches!(ui.key(repeat, None, None), Action::None));
        assert!(!stop.is_cancelled());
        // Mirror the real pump: foreground clipboard cancellation wins over
        // stopping admitted work, even while a Turn is running.
        assert_eq!(ui.stop_key(key, Some(target.clone())), None);
        assert!(
            visible_status(&ui, None, 100)
                .unwrap()
                .starts_with("Ctrl-C cancels paste")
        );
        assert!(matches!(ui.key(key, None, None), Action::None));
        assert!(
            stop.is_cancelled(),
            "one fresh press must cancel unadmitted clipboard acquisition"
        );
        assert!(ui.gestures.prompt().is_none());
        finish_clipboard_paste(&mut ui).await.unwrap();
        assert_eq!(ui.status, "Paste cancelled");
        assert!(!fixture.control.state().stop_requested);
        for extra in [key, repeat, key] {
            assert_eq!(ui.stop_key(extra, Some(target.clone())), Some(false));
            assert!(matches!(ui.key(extra, None, None), Action::None));
        }
        assert_eq!(
            (ui.editor.draft.as_str(), ui.editor.cursor),
            ("keep 🦀", "keep ".len())
        );
        assert_eq!(ui.editor.attachments.len(), 1);
        fixture.control.shutdown().await;
    }
}

#[tokio::test]
async fn clipboard_cancellation_keeps_worker_failures_observable() {
    for panic in [false, true] {
        let stop = CancellationToken::new();
        stop.cancel();
        let mut ui = Frontend {
            clipboard_job: Some(ClipboardJob {
                stop,
                task: tokio::spawn(async move {
                    assert!(!panic, "clipboard worker panicked");
                    Err(anyhow::anyhow!("clipboard helper join failed"))
                }),
            }),
            ..Frontend::default()
        };
        ui.insert("retained 🦀");
        let error = finish_clipboard_paste(&mut ui).await.unwrap_err();
        assert!(
            error.to_string().contains(if panic {
                "clipboard reader stopped"
            } else {
                "clipboard helper join failed"
            }),
            "{error:#}"
        );
        assert_eq!(ui.editor.draft, "retained 🦀");
        assert_ne!(ui.status, "Paste cancelled");
    }
}

#[tokio::test]
async fn returned_input_cannot_claim_a_composer_with_pending_clipboard_input() {
    for join_first in [false, true] {
        for (paste, expected, image_count) in [
            (
                PreparedPaste::Text("new input 🦀".into()),
                "new input 🦀",
                0,
            ),
            (
                PreparedPaste::Files(vec![PathBuf::from("/tmp/new file.rs")]),
                "/tmp/new file.rs",
                0,
            ),
            (
                PreparedPaste::Image(ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255]).unwrap()),
                "",
                1,
            ),
        ] {
            let pasted_image = match &paste {
                PreparedPaste::Image(image) => Some(image.content.clone()),
                _ => None,
            };
            let (release, held) = tokio::sync::oneshot::channel();
            let mut ui = Frontend {
                clipboard_job: Some(ClipboardJob {
                    stop: CancellationToken::new(),
                    task: tokio::spawn(async move { Ok(Some(held.await.unwrap())) }),
                }),
                ..Frontend::default()
            };
            let return_input = |ui: &mut Frontend| {
                ui.return_draft(
                    EditorDraft {
                        literal: "  queued 雪\n".into(),
                        cursor: 2,
                    },
                    vec![
                        AttachmentSource::ImageFile("queued.png".into()),
                        AttachmentSource::Text(ion_app::attachments::TextFile {
                            name: "queued.rs".into(),
                            text: "queued context".into(),
                        }),
                    ],
                );
            };
            if join_first {
                release
                    .send(paste)
                    .unwrap_or_else(|_| panic!("clipboard worker is retained"));
                finish_clipboard_paste(&mut ui).await.unwrap();
                return_input(&mut ui);
            } else {
                return_input(&mut ui);
                assert!(
                    ui.editor.draft.is_empty(),
                    "a pending paste already occupies the composer"
                );
                assert!(ui.editor.attachments.is_empty());
                assert_eq!(ui.editor.recovered.len(), 1);
                release
                    .send(paste)
                    .unwrap_or_else(|_| panic!("clipboard worker is retained"));
                finish_clipboard_paste(&mut ui).await.unwrap();
            }
            assert_eq!(ui.editor.draft, expected);
            assert_eq!(ui.editor.attachments.len(), image_count);
            ui.recover_draft();
            assert_eq!(
                (ui.editor.draft.as_str(), ui.editor.cursor),
                ("  queued 雪\n", 2)
            );
            assert!(
                matches!(&ui.editor.attachments[..], [AttachmentSource::ImageFile(path), AttachmentSource::Text(_)] if path == std::path::Path::new("queued.png"))
            );
            assert!(
                matches!(&ui.editor.attachments[1], AttachmentSource::Text(file) if file.name == "queued.rs")
            );
            assert!(
                matches!(&ui.editor.attachments[1], AttachmentSource::Text(file) if file.text == "queued context")
            );
            ui.recover_draft();
            assert_eq!(ui.editor.draft, expected);
            assert_eq!(ui.editor.cursor, expected.len());
            assert_eq!(ui.editor.attachments.len(), image_count);
            if let Some(expected) = pasted_image {
                let [AttachmentSource::Image(ion_ai::LoadedImage { content, .. })] =
                    &ui.editor.attachments[..]
                else {
                    panic!("new image must retain its own typed content");
                };
                assert_eq!(content, &expected);
            }
        }
    }
}

#[tokio::test]
async fn clipboard_completion_without_input_does_not_promote_a_returned_draft() {
    for (cancel, completion) in [
        (false, Ok(None)),
        (
            true,
            Ok(Some(PreparedPaste::Text("cancelled input".into()))),
        ),
        (false, Err(anyhow::anyhow!("clipboard fixture failure"))),
    ] {
        let failed = completion.is_err();
        let stop = CancellationToken::new();
        if cancel {
            stop.cancel();
        }
        let mut ui = Frontend {
            clipboard_job: Some(ClipboardJob {
                stop,
                task: tokio::spawn(async move { completion }),
            }),
            ..Frontend::default()
        };
        // Even a finished worker retains custody until its publication is handled.
        let joined = (&mut ui.clipboard_job.as_mut().unwrap().task).await;
        ui.return_draft(EditorDraft::at_end("returned".into()), Vec::new());
        assert!(ui.editor.draft.is_empty());
        assert_eq!(ui.editor.recovered.len(), 1);
        let result = clipboard_input::finish_joined_clipboard_paste(&mut ui, joined);
        assert_eq!(result.is_err(), failed);
        if let Err(error) = result {
            assert_eq!(error.to_string(), "clipboard fixture failure");
        }
        assert!(!ui.clipboard_pending());
        assert!(ui.editor.draft.is_empty());
        assert!(ui.editor.attachments.is_empty());
        ui.recover_draft();
        assert_eq!(ui.editor.draft, "returned");
    }
}

#[tokio::test]
async fn returned_input_does_not_move_a_pending_paste_out_of_browsed_history() {
    let (release, held) = tokio::sync::oneshot::channel();
    let mut ui = Frontend {
        editor: Editor {
            prompt_history: vec!["history target".into()].into(),
            ..Editor::default()
        },
        clipboard_job: Some(ClipboardJob {
            stop: CancellationToken::new(),
            task: tokio::spawn(async move { Ok(Some(held.await.unwrap())) }),
        }),
        ..Frontend::default()
    };
    ui.editor.history_previous();
    ui.return_draft(EditorDraft::at_end("returned".into()), Vec::new());
    assert_eq!(ui.editor.draft, "history target");
    release
        .send(PreparedPaste::Text("paste + ".into()))
        .unwrap_or_else(|_| panic!("clipboard worker is retained"));
    finish_clipboard_paste(&mut ui).await.unwrap();
    assert_eq!(ui.editor.draft, "paste + history target");
    ui.recover_draft();
    assert_eq!(ui.editor.draft, "returned");
    ui.recover_draft();
    assert_eq!(ui.editor.draft, "paste + history target");
}

#[tokio::test]
async fn returned_command_text_cannot_claim_a_pending_clipboard_paste() {
    let (release, held) = tokio::sync::oneshot::channel();
    let mut ui = Frontend {
        clipboard_job: Some(ClipboardJob {
            stop: CancellationToken::new(),
            task: tokio::spawn(async move { Ok(Some(held.await.unwrap())) }),
        }),
        ..Frontend::default()
    };
    ui.return_command_source(EditorDraft::at_end("! printf previous".into()));
    assert!(ui.editor.draft.is_empty());
    release
        .send(PreparedPaste::Files(vec![PathBuf::from(
            "/tmp/new file.rs",
        )]))
        .unwrap_or_else(|_| panic!("clipboard worker is retained"));
    finish_clipboard_paste(&mut ui).await.unwrap();
    assert_eq!(ui.editor.draft, "/tmp/new file.rs");
    ui.recover_draft();
    assert_eq!(ui.editor.draft, "! printf previous");
    ui.recover_draft();
    assert_eq!(ui.editor.draft, "/tmp/new file.rs");
}

#[test]
fn empty_recovery_preserves_browsed_prompt_and_unsent_draft() {
    let mut ui = Frontend::default();
    ui.insert("unsent 雪");
    ui.editor.cursor = 2;
    ui.editor.prompt_history = vec!["prior prompt".into()].into();
    ui.editor.history_previous();
    let before = (ui.editor.draft.clone(), ui.editor.cursor);
    ui.status = "Existing feedback".into();
    ui.recover_draft();
    assert_eq!((ui.editor.draft.clone(), ui.editor.cursor), before);
    assert_eq!(ui.status, "Existing feedback");
    ui.editor.history_next();
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("unsent 雪", 2)
    );
}

#[test]
fn returned_command_text_preserves_the_unsent_draft_under_browsed_history() {
    let mut ui = Frontend::default();
    ui.insert("new unsent 雪");
    ui.editor.cursor = "new ".len();
    ui.editor.prompt_history = vec!["history target".into()].into();
    ui.editor.history_previous();
    ui.return_command_source(EditorDraft::at_end("/session".into()));
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("new unsent 雪", "new ".len())
    );
    ui.recover_draft();
    assert_eq!(ui.editor.draft, "/session");
    ui.recover_draft();
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("new unsent 雪", "new ".len())
    );
}

#[tokio::test]
async fn completed_file_paste_clears_reader_status() {
    let mut ui = Frontend {
        status: "Reading clipboard…".into(),
        clipboard_job: Some(ClipboardJob {
            stop: CancellationToken::new(),
            task: tokio::spawn(async {
                Ok(Some(PreparedPaste::Files(vec![PathBuf::from(
                    "/tmp/path with spaces.txt",
                )])))
            }),
        }),
        ..Frontend::default()
    };
    finish_clipboard_paste(&mut ui).await.unwrap();
    assert_eq!(ui.editor.draft, "/tmp/path with spaces.txt");
    assert!(ui.status.is_empty());
}

#[tokio::test]
async fn pending_clipboard_stays_with_composer_when_settings_opens() {
    for (paste, expected, added_image) in [
        (
            PreparedPaste::Text("pasted\n🦀".into()),
            "before pasted\n🦀after",
            0,
        ),
        (
            PreparedPaste::Files(vec![
                PathBuf::from("/tmp/a b.rs"),
                PathBuf::from("/tmp/c.rs"),
            ]),
            "before /tmp/a b.rs\n/tmp/c.rs after",
            0,
        ),
        (
            PreparedPaste::Image(ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255]).unwrap()),
            "before after",
            1,
        ),
    ] {
        let (release, held) = tokio::sync::oneshot::channel();
        let mut ui = Frontend {
            status: "Reading clipboard…".into(),
            clipboard_job: Some(ClipboardJob {
                stop: CancellationToken::new(),
                task: tokio::spawn(async move { Ok(Some(held.await.unwrap())) }),
            }),
            ..Frontend::default()
        };
        ui.insert("before after");
        ui.editor.cursor = "before ".len();
        ui.attach(AttachmentSource::ImageFile("retained.png".into()));
        ui.editor
            .attachments
            .push(AttachmentSource::Text(ion_app::attachments::TextFile {
                name: "retained.rs".into(),
                text: "literal file contents".into(),
            }));
        // /settings is intentionally allowed during clipboard acquisition.
        ui.open_settings(ion_core::CompletionDelivery::Inbox);
        ui.key(
            KeyEvent::new(KeyCode::Char('t'), Modifiers::NONE),
            None,
            None,
        );
        assert_eq!(ui.pickers.active().unwrap().query, "t");
        release
            .send(paste)
            .unwrap_or_else(|_| panic!("clipboard worker is retained"));
        finish_clipboard_paste(&mut ui).await.unwrap();
        assert_eq!(ui.editor.draft, expected);
        assert_eq!(ui.editor.cursor, expected.len() - "after".len());
        assert_eq!(ui.editor.attachments.len(), 2 + added_image);
        assert!(
            matches!(&ui.editor.attachments[1], AttachmentSource::Text(file) if file.text == "literal file contents")
        );
        let picker = ui.pickers.active().expect("paste must not close Settings");
        assert_eq!(
            (picker.title, picker.query.as_str(), picker.selected),
            ("Settings", "t", 0)
        );
        ui.pickers.close();
        if added_image == 0 {
            ui.key(
                KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
                None,
                None,
            );
            assert_eq!(
                ui.editor.draft, "before after",
                "paste is one composer undo edit"
            );
            assert_eq!(ui.editor.cursor, "before ".len());
        }
    }
}

#[tokio::test]
async fn pending_clipboard_keeps_literal_input_before_admission() {
    for (literal, modifiers) in [
        ("prompt", Modifiers::NONE),
        ("  /skill:audit ARG\n", Modifiers::NONE),
        ("  /check ARG\n", Modifiers::ALT),
    ] {
        let mut ui = Frontend {
            editor: Editor {
                draft: literal.into(),
                cursor: 2,
                ..Editor::default()
            },
            clipboard_job: Some(ClipboardJob {
                stop: CancellationToken::new(),
                task: tokio::spawn(std::future::pending()),
            }),
            ..Frontend::default()
        };
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Enter, modifiers), None, None),
            Action::None
        ));
        assert_eq!(ui.editor.draft, literal);
        assert_eq!(ui.editor.cursor, 2);
        assert!(ui.editor.recovered.is_empty());
        ui.clipboard_job.take().unwrap().task.abort();
    }
}

#[test]
fn fork_restore_refuses_lossy_shapes_without_discarding_editor() {
    let mut multipart = Message::user_input("first".into(), []);
    multipart.content.push(Content::Text("second".into()));
    for input in [
        multipart,
        Message::user_input("x".repeat(MAX_DRAFT + 1), []),
    ] {
        let mut ui = Frontend {
            editor: Editor {
                draft: "keep unsent".into(),
                cursor: 4,
                attachments: vec![
                    ion_ai::normalize_rgba(1, 1, vec![0, 255, 0, 255])
                        .unwrap()
                        .into(),
                ],
                ..Editor::default()
            },
            ..Frontend::default()
        };
        assert!(ui.restore_input(input).is_err());
        assert_eq!(ui.editor.draft, "keep unsent");
        assert_eq!(ui.editor.cursor, 4);
        assert_eq!(ui.editor.attachments.len(), 1);
    }
}

#[test]
fn completion_acceptance_requires_a_press_but_literal_tabs_still_repeat() {
    for (keys, accept) in [
        (
            KeyBindings::default(),
            KeyEvent::new(KeyCode::Tab, Modifiers::NONE),
        ),
        (
            KeyBindings::default(),
            KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
        ),
        (
            KeyBindings::parse(br#"{"tui.select.confirm":"z"}"#).unwrap(),
            KeyEvent::new(KeyCode::Char('z'), Modifiers::NONE),
        ),
    ] {
        let mut ui = Frontend {
            keys,
            ..Frontend::default()
        };
        for ch in "/hel".chars() {
            ui.key(
                KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE),
                None,
                None,
            );
        }
        for _ in 0..3 {
            ui.editor.completion.painted_rows(80, 5, &ui.keys);
            assert!(matches!(
                ui.key(
                    KeyEvent {
                        repeat: true,
                        ..accept
                    },
                    None,
                    None
                ),
                Action::None
            ));
            assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("/hel", 4));
            assert!(ui.editor.completion.active());
        }
        let accepted = ui.key(accept, None, None);
        if accept.code != KeyCode::Tab {
            assert!(
                matches!(accepted, Action::Command(CommandInput::Editor(source)) if source.literal == "/help ")
            );
            assert!(ui.editor.draft.is_empty());
            continue;
        }
        assert!(matches!(accepted, Action::None));
        assert_eq!(ui.editor.draft, "/help ");
        assert!(matches!(
            ui.key(
                KeyEvent {
                    repeat: true,
                    ..KeyEvent::new(KeyCode::Enter, Modifiers::NONE)
                },
                None,
                None
            ),
            Action::None
        ));
        assert_eq!(ui.editor.draft, "/help ");
        assert!(
            matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None), Action::Command(CommandInput::Editor(source)) if source.literal == "/help ")
        );
    }
    let mut ui = Frontend::default();
    // Builtin arguments retain literal Tab rather than requesting file discovery.
    ui.insert("/help ");
    for _ in 0..2 {
        assert!(matches!(
            ui.key(
                KeyEvent {
                    repeat: true,
                    ..KeyEvent::new(KeyCode::Tab, Modifiers::NONE)
                },
                None,
                None
            ),
            Action::None
        ));
    }
    assert_eq!(ui.editor.draft, "/help \t\t");
}

#[test]
fn command_completion_preserves_arguments_and_requires_visible_selection() {
    let mut ui = published_ui();
    for ch in "/hel".chars() {
        assert!(matches!(
            ui.key(
                KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE),
                None,
                None
            ),
            Action::None
        ));
    }
    assert!(ui.editor.completion.active());
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "/help ");
    assert!(ui.editor.recovered.is_empty());
    assert!(ui.conversation.has_published_prefix());
    assert!(ui.pending_history_rows(80).is_empty());
    assert!(
        matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None), Action::Command(CommandInput::Editor(source)) if source.literal == "/help " && source.cursor == 6)
    );

    ui.insert("  /help focus 🦀");
    ui.editor.cursor = "  /hel".len();
    ui.refresh_completion(None, None, false);
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    assert_eq!(ui.editor.draft, "  /help focus 🦀");
    assert_eq!(ui.editor.cursor, "  /help ".len());
    ui.editor.draft.clear();
    ui.editor.cursor = 0;
    ui.insert("/re");
    // Pasted ambiguous names open discovery before accepting a proposal.
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    assert_eq!(ui.editor.draft, "/re");
    assert!(ui.editor.completion.active());
    ui.key(KeyEvent::new(KeyCode::Esc, Modifiers::NONE), None, None);
    assert!(!ui.editor.completion.active());
    assert_eq!(ui.editor.draft, "/re");
    ui.editor.draft.clear();
    ui.editor.cursor = 0;
    ui.insert("/fork");
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    assert!(ui.editor.completion.active());
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    ui.key(KeyEvent::new(KeyCode::Down, Modifiers::NONE), None, None);
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
        Action::Command(CommandInput::Editor(source)) if source.literal == "/fork-after "
    ));
    ui.editor.draft.clear();
    ui.editor.cursor = 0;
    ui.insert("/re");
    ui.editor
        .completion
        .refresh(&ui.editor.draft, ui.editor.cursor, None, None, None, false);
    assert!(
        ui.editor
            .completion
            .painted_rows(80, 1, &ui.keys)
            .is_empty()
    );
    // A menu that cannot fit is not an invisible keyboard target.
    assert!(
        matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None), Action::Command(CommandInput::Editor(source)) if source.literal == "/re" && source.cursor == 3)
    );
}

#[test]
fn prompt_history_restores_unsent_draft_and_moves_between_lines() {
    let mut ui = Frontend {
        editor: Editor {
            prompt_history: vec!["first".into(), "second\nline".into()].into(),
            ..Editor::default()
        },
        ..Frontend::default()
    };
    ui.insert("unsent");
    ui.editor.publish_editor_width(80);
    let up = KeyEvent::new(KeyCode::Up, Modifiers::NONE);
    let down = KeyEvent::new(KeyCode::Down, Modifiers::NONE);
    ui.key(up, None, None);
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("unsent", 0));
    ui.key(up, None, None);
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("second\nline", 0)
    );
    ui.key(down, None, None);
    assert_eq!(ui.editor.cursor, "second\n".len());
    ui.key(up, None, None);
    assert_eq!(ui.editor.cursor, 0);
    ui.key(up, None, None);
    assert_eq!(ui.editor.draft, "first");
    ui.key(down, None, None);
    assert_eq!(ui.editor.draft, "second\nline");
    assert_eq!(ui.editor.cursor, "second\nline".len());
    ui.key(down, None, None);
    assert_eq!((ui.editor.draft.as_str(), ui.editor.cursor), ("unsent", 0));
    ui.key(down, None, None);
    assert_eq!(ui.editor.cursor, "unsent".len());
}

#[test]
fn composer_keeps_complete_error_feedback_and_source_cursor_at_common_widths() {
    let status = "Editor failed: cannot read edited draft /temporary/private-editor/draft.md: not a regular file; original draft retained";
    for mode in [TuiMode::Inline, TuiMode::Fullscreen] {
        let mut ui = Frontend {
            status: status.into(),
            mode,
            ..Frontend::default()
        };
        ui.insert("first α\nsecond line\nlast 🦀");
        ui.editor.cursor = ui.editor.draft.len() - '🦀'.len_utf8();
        let source = ui.editor.draft.clone();
        let source_cursor = ui.editor.cursor;
        for width in [40, 80] {
            let dock = dock::Dock::prepare(&mut ui, None, None, &[], width, 24);
            let (row, column) = dock.cursor.expect("composer cursor remains visible");
            let feedback = dock.rows[..row - 3]
                .iter()
                .map(ToString::to_string)
                .collect::<String>();
            assert_eq!(feedback, status, "incomplete feedback at {width} columns");
            assert_eq!(dock.rows[row - 3].to_string(), "─".repeat(width));
            assert_eq!(dock.rows[row + 1].to_string(), "─".repeat(width));
            assert_eq!(dock.rows[row - 2].to_string(), "› first α");
            assert_eq!(dock.rows[row - 1].to_string(), "  second line");
            assert_eq!(dock.rows[row].to_string(), "  last 🦀");
            assert_eq!(column, 7);
            assert_eq!(dock.body_rows + dock.rows.len(), 24);
            assert!(dock.rows.iter().all(|line| line.width() <= width));
            assert_eq!(ui.editor.draft, source);
            assert_eq!(ui.editor.cursor, source_cursor);
        }
    }
}

#[test]
fn composer_keeps_activity_separate_from_feedback_and_falls_back_to_spinner() {
    let mut ui = Frontend {
        status: "Draft saved".into(),
        ..Frontend::default()
    };
    let mut operation = ActiveOperation {
        kind: activity::OperationKind::Coding,
        stop_requested: false,
    };
    for (width, label) in [
        (80, "Working (Esc to interrupt)"),
        (20, "Working"),
        (11, ""),
    ] {
        let dock = dock::Dock::prepare(&mut ui, Some(operation), None, &[], width, 24);
        let (caret, _) = dock.cursor.unwrap();
        let rule = dock.rows[caret - 1].to_string();
        assert_eq!(dock.rows[caret - 2].to_string(), "Draft saved");
        assert!(rule.contains('⠋') && rule.contains(label));
        assert_eq!(rule.contains("Working"), !label.is_empty());
        assert_eq!(rule.contains("to interrupt"), width == 80);
        assert_eq!(dock.rows[caret - 1].width(), width);
    }
    operation.stop_requested = true;
    let dock = dock::Dock::prepare(&mut ui, Some(operation), None, &[], 80, 24);
    assert!(
        dock.rows
            .iter()
            .any(|row| row.to_string().starts_with("Cancelling turn…"))
    );
    assert!(!dock.rows.iter().any(|row| row.to_string().contains('⠋')));
}

#[test]
fn composer_bounds_overflowing_feedback_without_hiding_the_caret() {
    for mode in [TuiMode::Inline, TuiMode::Fullscreen] {
        let mut ui = Frontend {
            status: format!("diagnostic \x1b[31m\t界e\u{301}\n{}", "detail ".repeat(128)),
            mode,
            ..Frontend::default()
        };
        ui.insert("first\nlast 🦀");
        ui.editor.cursor = ui.editor.draft.len() - '🦀'.len_utf8();
        for width in [1, 2, 8, 40] {
            for height in 1..=8 {
                let dock = dock::Dock::prepare(&mut ui, None, None, &[], width, height);
                assert_eq!(dock.body_rows + dock.rows.len(), height);
                assert!(dock.rows.iter().all(|line| line.width() <= width));
                assert!(dock.rows.iter().all(|line| !line.to_string().contains('─')));
                let (row, column) = dock.cursor.expect("feedback cannot displace the caret");
                assert!(row < dock.rows.len() && usize::from(column) < width);
                assert!(
                    dock.rows
                        .iter()
                        .all(|line| !line.to_string().contains(['\x1b', '\t', '\n']))
                );
                if height > 1 {
                    assert!(dock.rows[row - 1].to_string().ends_with('…'));
                }
                if width >= 8 && height >= 4 {
                    let feedback = dock.rows[..row]
                        .iter()
                        .map(ToString::to_string)
                        .collect::<String>();
                    assert!(feedback.starts_with("diagnostic"));
                }
            }
        }
    }
}

#[test]
fn picker_selection_stays_visible_beside_wrapped_query_and_status() {
    let mut ui = Frontend {
        status: "Ready".into(),
        ..Frontend::default()
    };
    for selected in [0, 1, 19] {
        ui.pickers.open(Picker {
            title: "Choose file",
            query: "matching-long-project-file".into(),
            selected,
            items: (0..20)
                .map(|index| PickerItem {
                    label: format!("{index:02}-matching-long-project-file.rs"),
                    detail: None,
                    value: PickerValue::Login(format!("file-{index}")),
                })
                .collect(),
        });
        for width in [8, 12, 80] {
            for height in 2..12 {
                let dock =
                    dock::Dock::prepare(&mut ui, None, None, &[], width as usize, height as usize);
                let (rows, cursor) = (dock.rows, dock.cursor);
                assert_eq!(dock.body_rows + rows.len(), height as usize);
                assert!(rows.iter().all(|row| row.width() <= width as usize));
                assert!(
                    rows.iter()
                        .any(|row| row.to_string().starts_with(&format!("› {selected:02}-"))),
                    "selected item hidden at {width}x{height}"
                );
                let (row, column) = cursor.expect("query cursor stays visible");
                assert!(row < rows.len() && column < width);
            }
        }
    }
}

#[test]
fn session_picker_detail_never_hides_the_selected_row() {
    let mut ui = Frontend {
        status: "Ready".into(),
        ..Frontend::default()
    };
    ui.pickers.open(Picker {
        title: "Resume session",
        query: "saved".into(),
        selected: 2,
        items: navigation::session_items(
            (0..3)
                .map(|index| ion_app::SessionBrowseEntry {
                    summary: ion_app::SessionSummary {
                        id: format!("019abc{index:02}-f012-4567-89ab-cdef01234567")
                            .parse()
                            .unwrap(),
                        path: PathBuf::from(format!("/session-{index}")),
                        cwd: None,
                        name: Some("saved task".into()),
                        preview: Some("saved prompt".into()),
                        latest_prompt: None,
                        model: Some(ion_ai::ModelRef {
                            provider: "smoke".into(),
                            model: "model".into(),
                        }),
                        turns: index + 1,
                        updated: std::time::UNIX_EPOCH,
                    },
                    conversation: String::new(),
                })
                .collect(),
            Some("019abc02-f012-4567-89ab-cdef01234567"),
            false,
            std::time::UNIX_EPOCH,
        ),
    });
    for width in [8, 12, 80] {
        for height in 2..12 {
            let dock =
                dock::Dock::prepare(&mut ui, None, None, &[], width as usize, height as usize);
            let rows = dock.rows;
            assert_eq!(dock.body_rows + rows.len(), height as usize);
            assert!(rows.iter().all(|row| row.width() <= width as usize));
            assert!(
                rows.iter().any(|row| {
                    let row = row.to_string();
                    row.starts_with('›') && (width < 24 || row.contains("019abc02-f01"))
                }),
                "selected Session hidden at {width}x{height}"
            );
            if height >= 6 && width >= 80 {
                assert!(
                    rows.iter()
                        .any(|row| row.to_string().contains("id 019abc02")),
                    "selected metadata missing at {width}x{height}"
                );
            }
        }
    }
}

#[test]
fn resource_completion_preserves_literal_commands_and_terminal_control_names() {
    let root = std::env::temp_dir().join(format!("ion-resource-menu-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(root.join(".ion/prompts")).unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".agents/skills/zzmenu-audit")).unwrap();
    fs::write(root.join(".agents/skills/zzmenu-audit/SKILL.md"), "---\nname: zzmenu-audit\ndescription: Explicit audit\ndisable-model-invocation: true\n---\nAudit instructions\n").unwrap();
    fs::write(
        root.join(".ion/prompts/zzmenu-check.md"),
        "ESC\x1b[31m 🦀\nFirst $1\n",
    )
    .unwrap();
    fs::write(
        root.join(".ion/prompts/new.md"),
        "Must not shadow terminal control\n",
    )
    .unwrap();
    let resources = Resources::load(
        &root,
        &root.join("config"),
        &ion_app::ResourceSelection {
            project: Some(ion_app::ProjectResourceApproval::new(&root).unwrap()),
            ..ion_app::ResourceSelection::default()
        },
    )
    .unwrap();
    let mut ui = published_ui();
    ui.insert("/zzmenu-ch");
    ui.editor.completion.refresh(
        &ui.editor.draft,
        ui.editor.cursor,
        Some(&resources),
        None,
        None,
        false,
    );
    for width in [1, 8, 24, 80] {
        let rows = ui.editor.completion.painted_rows(width, 5, &ui.keys);
        assert!(rows.len() <= 5);
        assert!(rows.iter().all(|row| !row.contains('\x1b')
            && unicode_width::UnicodeWidthStr::width(row.as_str()) <= width));
    }
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Tab, Modifiers::NONE),
            Some(&resources),
            None
        ),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "/zzmenu-check ");
    ui.insert("concurrency");
    assert!(
        matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), Some(&resources), None), Action::Command(CommandInput::Editor(source)) if source.literal == "/zzmenu-check concurrency" && source.cursor == source.literal.len())
    );
    assert!(ui.conversation.has_published_prefix());
    assert!(ui.pending_history_rows(80).is_empty());
    ui.insert("/zzmenu-au");
    ui.refresh_completion(Some(&resources), None, false);
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    ui.key(
        KeyEvent::new(KeyCode::Tab, Modifiers::NONE),
        Some(&resources),
        None,
    );
    assert_eq!(ui.editor.draft, "/skill:zzmenu-audit ");
    ui.replace_draft_atomic("/ne".into());
    ui.editor.completion.refresh(
        &ui.editor.draft,
        ui.editor.cursor,
        Some(&resources),
        None,
        None,
        false,
    );
    assert!(
        ui.editor
            .completion
            .painted_rows(100, 5, &ui.keys)
            .iter()
            .all(|row| !row.contains("[prompt]"))
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn file_completion_cannot_accept_clipped_or_unpublished_candidates() {
    let root = std::env::temp_dir().join(format!("ion-file-fence-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.rs"), "fixture").unwrap();
    for (width, budget, unpublished) in
        [(80, 1, false), (2, 5, false), (3, 5, false), (80, 5, true)]
    {
        let mut ui = Frontend {
            cwd: root.clone(),
            ..Frontend::default()
        };
        ui.insert("@ma");
        ui.refresh_completion(None, None, false);
        while ui.pickers.has_job() {
            assert!(ui.pickers.complete().await.is_none());
        }
        ui.refresh_completion(None, None, false);
        ui.editor.completion.painted_rows(width, budget, &ui.keys);
        if unpublished {
            ui.editor.completion.invalidate_visibility();
        }
        assert!(!ui.editor.completion.visible());
        // Even one unique file needs visible selection authority. A Tab may
        // reopen suggestions, but cannot blindly replace the literal token.
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None),
            Action::None
        ));
        assert_eq!(ui.editor.draft, "@ma");
        assert!(
            matches!(ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None), Action::Submit(text) if text.literal == "@ma")
        );
        ui.pickers.shutdown().await.unwrap();
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn automatic_file_suggestions_keep_edits_in_the_draft() {
    let root = std::env::temp_dir().join(format!("ion-complete-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fixture").unwrap();
    std::fs::write(root.join("src/skip.rs"), "ignored").unwrap();
    std::fs::write(root.join(".gitignore"), "src/skip.rs\n").unwrap();
    let mut ui = Frontend {
        cwd: root.clone(),
        ..Frontend::default()
    };
    ui.insert("Read\u{2003}@ next");
    ui.editor.cursor = "Read\u{2003}@".len();
    assert!(matches!(
        ui.key(
            KeyEvent::new(KeyCode::Char('m'), Modifiers::NONE),
            None,
            None
        ),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "Read\u{2003}@m next");
    assert!(
        ui.pickers.active().is_none(),
        "file suggestions are not a modal input owner"
    );
    assert!(
        ui.pickers.has_job(),
        "typing a file prefix should start cooperative discovery"
    );
    while ui.pickers.has_job() {
        assert!(ui.pickers.complete().await.is_none());
    }
    ui.refresh_completion(None, None, false);
    assert!(
        ui.editor
            .completion
            .painted_rows(80, 5, &ui.keys)
            .iter()
            .any(|row| row.contains("src/main.rs"))
    );
    assert!(ui.editor.completion.visible());
    // Search edits are actual draft edits; Escape discards no input.
    ui.key(
        KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE),
        None,
        None,
    );
    assert_eq!(ui.editor.draft, "Read\u{2003}@ma next");
    let original = (ui.editor.draft.clone(), ui.editor.cursor);
    ui.key(KeyEvent::new(KeyCode::Esc, Modifiers::NONE), None, None);
    assert_eq!((ui.editor.draft.clone(), ui.editor.cursor), original);
    ui.refresh_completion(None, None, false);
    assert!(
        !ui.editor.completion.active(),
        "drawing cannot reopen a dismissed suggestion"
    );
    ui.key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE), None, None);
    while ui.pickers.has_job() {
        assert!(ui.pickers.complete().await.is_none());
    }
    ui.refresh_completion(None, None, false);
    ui.editor.completion.painted_rows(80, 5, &ui.keys);
    assert!(matches!(
        ui.key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE), None, None),
        Action::None
    ));
    assert_eq!(ui.editor.draft, "Read\u{2003}@src/main.rs next");
    assert_eq!(ui.editor.cursor, "Read\u{2003}@src/main.rs ".len());
    // Accepting a suggestion is one undoable editor edit, never a submission.
    ui.key(
        KeyEvent::new(KeyCode::Char('_'), Modifiers::CONTROL),
        None,
        None,
    );
    assert_eq!((ui.editor.draft.clone(), ui.editor.cursor), original);
    ui.pickers.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn child_rows_are_bounded_in_both_transcript_modes() {
    use ion_core::{ChildRunPhase, ChildRunPreview, DelegationPartialOutput};
    use serde_json::json;

    let poisoned = format!(
        "FIRST\u{1b}[2J\u{202e}界\u{2069}LINE\n{}TAIL_MARKER",
        "token ".repeat(300)
    );
    let mut live = tool("subagent", None);
    live.activity.kind = ToolActivityKind::Subagent;
    live.state = ActivityState::Running;
    live.child_progress = Some(ChildRunPreview {
        run: uuid::Uuid::from_u128(1),
        session: uuid::Uuid::from_u128(2),
        elapsed_ms: 3100,
        phase: ChildRunPhase::Tool("read\u{202e}".into()),
        output: Some(DelegationPartialOutput {
            text: poisoned.clone(),
            ..Default::default()
        }),
    });
    let settled = |state, value| {
        let mut call = tool(
            "subagent",
            Some(ActivityResult {
                projection: None,
                value,
                image_mime_types: vec![],
                artifacts: vec![],
                is_error: state != ActivityState::Completed,
            }),
        );
        call.activity.kind = ToolActivityKind::Subagent;
        call.state = state;
        call
    };

    for (activity, status, preview) in [
        (live, "running", "Provisional"),
        (
            settled(
                ActivityState::Completed,
                json!({"outcome":{"kind":"joined","elapsed_ms":1200,"answer":poisoned}}),
            ),
            "completed",
            "Report",
        ),
        (
            settled(
                ActivityState::Failed,
                json!({"outcome":{"kind":"joined","error":poisoned}}),
            ),
            "failed",
            "Error",
        ),
        (
            settled(
                ActivityState::Failed,
                json!({"outcome":{"kind":"joined","execution_timed_out":true,"error":poisoned}}),
            ),
            "timed out",
            "Error",
        ),
        (
            settled(
                ActivityState::Failed,
                json!({"outcome":{"kind":"joined","receipt":{"end":"cancelled"},"error":poisoned}}),
            ),
            "cancelled",
            "Error",
        ),
        (
            settled(
                ActivityState::Completed,
                json!({"transferred":true,"join_expired":true,"outcome":null}),
            ),
            "backgrounded",
            "Join budget expired",
        ),
    ] {
        for width in [16, 38, 96] {
            for (output_detail, max_rows) in [
                (crate::tool_output::OutputDetail::Compact, 2),
                (crate::tool_output::OutputDetail::Expanded, 4),
            ] {
                let projection = history_with_tools(vec![activity.clone()]);
                let mut ui = Frontend {
                    output_detail,
                    conversation: conversation::fixtures::document(projection),
                    ..Frontend::default()
                };
                let options = crate::tool_output::RenderOptions::new(
                    output_detail,
                    ui.themes.theme(),
                    ui.thinking_visibility,
                    &ui.cwd,
                );
                let rows = if activity.result.is_some() {
                    // The rows emitted into native scrollback must agree with the
                    // fullscreen viewport's layout of the same committed source.
                    ui.presenter.publication(
                        &ui.conversation,
                        width,
                        conversation::Rows::Pending,
                        &options,
                    )
                } else {
                    ui.presenter.window(
                        &ui.conversation,
                        &mut ui.view,
                        (width, 16),
                        true,
                        true,
                        &options,
                    )
                };
                let full = ui.presenter.window(
                    &ui.conversation,
                    &mut ui.view,
                    (width, 16),
                    false,
                    activity.result.is_none(),
                    &options,
                );
                let child_rows = |rows: Vec<Line<'static>>| {
                    rows.iter()
                        .map(ToString::to_string)
                        .skip_while(|row| !row.contains("Subagent"))
                        .collect::<Vec<_>>()
                };
                let rows = child_rows(rows);
                assert_eq!(rows, child_rows(full));
                assert!(!rows.is_empty() && rows.len() <= max_rows, "{rows:?}");
                assert!(
                    rows.iter().all(|row| row.width() <= width
                        && !row.contains(['\u{1b}', '\u{202e}', '\u{2069}']))
                );
                let content = rows.join("\n");
                assert!(!content.contains("TAIL_MARKER"));
                assert_eq!(content.contains("Provisional"), preview == "Provisional");
                if width >= 38 {
                    assert!(rows[0].contains(status), "{content}");
                    assert!(rows[1].contains(preview), "{content}");
                }
                if width == 96 && preview == "Provisional" {
                    assert!(rows[0].contains("3.1s · tool read"), "{content}");
                }
            }
        }
    }
}
