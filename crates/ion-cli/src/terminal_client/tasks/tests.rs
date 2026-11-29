use super::*;
use crate::keybindings::KeyAction;
use crate::terminal_client::{TuiMode, evidence, interaction::InputTarget, modal_rows};
use crate::tool_output::delegation::ChildRun;
use ion_core::{
    ActivityGroup, ActivityResult, ActivityState, ToolActivity, ToolActivityKind, ToolOccurrence,
    TranscriptActivity, TranscriptActivityIdentity, TranscriptItem, TranscriptProjection,
    TranscriptSource,
};
use ion_terminal::{KeyCode, Modifiers};
use serde_json::json;
use uuid::Uuid;

fn job(run: ChildRun, joined: bool) -> BackgroundJobStatus {
    BackgroundJobStatus {
        completion: None,
        id: run.run,
        child: run.session,
        model: ion_ai::ModelRef {
            provider: "fixture".into(),
            model: "offline".into(),
        },
        parent: Uuid::from_u128(9),
        path: "child.sqlite".into(),
        joined,
        end: joined.then_some(ion_core::TurnEndReason::Completed),
        progress: None,
        error: None,
    }
}

#[test]
fn focus_matches_the_full_run_and_session_on_running_or_finished_jobs() {
    let child = ChildRun {
        run: Uuid::from_u128(2),
        session: Uuid::from_u128(5),
    };
    let earlier_run = job(
        ChildRun {
            run: Uuid::from_u128(1),
            ..child
        },
        true,
    );
    for joined in [false, true] {
        let jobs = [earlier_run.clone(), job(child, joined)];
        let target = TaskTarget::Run(child);
        let mut picker = focused(&jobs, target);
        assert_eq!(picker.selected, 1);
        assert!(
            matches!(picker.items[picker.selected].value, PickerValue::Task(TaskChoice::Open(id)) if id == child.run)
        );
        let mut reordered = task_list(&[jobs[1].clone(), jobs[0].clone()], 0);
        refresh_selection(&mut reordered, &picker);
        assert_eq!(reordered.selected, 0);
        assert!(
            matches!(reordered.items[0].value, PickerValue::Task(TaskChoice::Open(id)) if id == child.run)
        );

        picker = focused(&jobs[..1], target);
        assert_eq!(picker.title, "Child run not retained");
        assert!(matches!(
            picker.items[0].value,
            PickerValue::Task(TaskChoice::List)
        ));
        let mismatch = job(
            ChildRun {
                session: Uuid::from_u128(6),
                ..child
            },
            joined,
        );
        assert_eq!(focused(&[mismatch], target).title, "Child run not retained");
    }
}

#[test]
fn child_detail_jump_parks_the_prior_view_picker_and_draft() {
    let child = ChildRun {
        run: Uuid::from_u128(2),
        session: Uuid::from_u128(5),
    };
    let occurrence = ToolOccurrence {
        assistant_entry: 2,
        ordinal: 0,
    };
    let activity = TranscriptActivity {
        identity: TranscriptActivityIdentity::Tool(occurrence),
        call_id: "subagent-1".into(),
        name: "subagent".into(),
        activity: ToolActivity {
            kind: ToolActivityKind::Subagent,
            subject: None,
        },
        arguments: json!({"action":"start","task":"task text ".repeat(120)}),
        result: Some(ActivityResult {
            value: json!({"id":child.run,"child_session": child.session,
                "outcome":{"kind":"joined","elapsed_ms":500,"answer":"historical answer"}}),
            projection: None,
            artifacts: vec![],
            image_mime_types: vec![],
            is_error: false,
        }),
        state: ActivityState::Completed,
        child_progress: None,
        children: vec![],
    };
    for mode in [TuiMode::Inline, TuiMode::Fullscreen] {
        let mut ui = Frontend {
            mode,
            conversation: super::super::conversation::Conversation::history_page(
                TranscriptProjection {
                    items: vec![TranscriptItem::ActivityGroup(ActivityGroup {
                        source: TranscriptSource { entry: 2, part: 0 },
                        turn: 1,
                        activities: vec![activity.clone()],
                        thinking: vec![],
                        open: false,
                    })],
                },
            ),
            ..Frontend::default()
        };
        ui.insert("dr🦀aft");
        ui.editor.cursor = 2;
        ui.pickers.open(Picker {
            title: "Tool results",
            query: "subagent".into(),
            selected: 0,
            items: vec![],
        });
        ui.open_live_details(evidence::Select::Number(1));
        let key = |code| KeyEvent::new(code, Modifiers::NONE);
        let top = modal_rows(&mut ui, None, 80, 12).0;
        assert!(
            top.iter()
                .any(|row| row.to_string().to_lowercase().contains("t /tasks"))
        );
        ui.details
            .as_mut()
            .unwrap()
            .view
            .navigate(KeyAction::PageDown);
        let parked = modal_rows(&mut ui, None, 80, 12).0;
        assert_ne!(parked, top);
        let Action::ChildTasks(target) = ui.key(key(KeyCode::Char('t')), None, None) else {
            panic!("the detail key must carry an exact target");
        };
        assert_eq!(target, TaskTarget::Run(child));
        jump(&mut ui, None, target);
        assert_eq!(ui.input_target(), InputTarget::Picker);
        assert_eq!(ui.pickers.active().unwrap().title, "Child run not retained");
        ui.key(key(KeyCode::Esc), None, None);
        assert_eq!(ui.input_target(), InputTarget::Details);
        assert_eq!(modal_rows(&mut ui, None, 80, 12).0, parked);
        ui.key(key(KeyCode::Esc), None, None);
        assert_eq!(ui.pickers.active().unwrap().query, "subagent");
        ui.key(key(KeyCode::Esc), None, None);
        assert_eq!(ui.input_target(), InputTarget::Composer);
        assert_eq!((&*ui.editor.draft, ui.editor.cursor), ("dr🦀aft", 2));
        ui.key(key(KeyCode::Char('X')), None, None);
        assert_eq!(ui.editor.draft, "drX🦀aft");
    }
}
