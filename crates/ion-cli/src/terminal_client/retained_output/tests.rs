use super::*;
use crate::terminal_client::{evidence, modal_rows, session_io, tests::Fixture};
use ion_ai::{
    Content, Message, ModelResponse, ModelStreamEvent, ResponseTermination, Role, Script,
    ScriptedModelService, ToolCall, ToolSpec, Usage,
};
use ion_core::{
    Agent, ArtifactPage, ToolActivityKind, ToolDefinition, ToolExecutor, ToolExposure,
    ToolInvocation, ToolOutput, ToolPresentation, ToolRegistration, ToolSet, ToolSource,
};
use ion_terminal::{KeyCode, KeyEvent, Modifiers};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const PAGE_BYTES: usize = 16 * 1024;

struct Command;

impl ToolSource for Command {
    fn registrations(self: Arc<Self>) -> Vec<ToolRegistration> {
        vec![ToolRegistration::new(
            ToolDefinition {
                spec: ToolSpec {
                    name: "capture".into(),
                    description: "fixture command".into(),
                    input_schema: json!({"type":"object"}),
                },
                result_schema: None,
                presentation: ToolPresentation::static_target(ToolActivityKind::Command, "fixture"),
                exposure: ToolExposure::Direct,
            },
            self,
        )]
    }
}

impl ToolExecutor for Command {
    fn execute<'a>(&'a self, invocation: ToolInvocation<'a>) -> ion_ai::BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let sink = invocation.artifact_sink().unwrap();
            let stdout = format!("{}🦀 SECOND PAGE\n", "a".repeat(PAGE_BYTES - 2));
            let mut out = sink.start("stdout").unwrap();
            out.write_bytes(stdout.as_bytes()).await.unwrap();
            let mut err = sink.start("stderr").unwrap();
            err.write_bytes(b"bad\x00\xff").await.unwrap();
            ToolOutput {
                artifacts: vec![
                    out.finish_async(true).await.unwrap(),
                    err.finish_async(false).await.unwrap(),
                ],
                ..ToolOutput::success(json!({"stdout":"preview only"}))
            }
        })
    }
}

async fn record(fixture: &Fixture) {
    let reply = |content| {
        Script::Stream(vec![ModelStreamEvent::Completed(ModelResponse {
            message: Message {
                role: Role::Assistant,
                content,
                provider_replay: None,
            },
            usage: Usage::unknown(),
            termination: ResponseTermination::Completed,
            returned_model: None,
        })])
    };
    let source: Arc<dyn ToolSource> = Arc::new(Command);
    let model = Arc::new(ScriptedModelService::new([
        reply(vec![Content::ToolCall(ToolCall {
            id: "capture".into(),
            name: "capture".into(),
            arguments: json!({}),
            raw_arguments: None,
        })]),
        reply(vec![Content::Text("done".into())]),
    ]));
    let agent = Agent::with_tool_set(
        model,
        Arc::new(ToolSet::new([source])),
        fixture.control.agent().model().clone(),
    );
    agent
        .submit(
            fixture.control.session().clone(),
            "capture".into(),
            "fixture".into(),
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
}

fn press(ui: &mut Frontend, code: KeyCode) -> Action {
    ui.key(KeyEvent::new(code, Modifiers::NONE), None, None)
}

fn step(fixture: &Fixture, ui: &mut Frontend, key: KeyCode) {
    let Action::ReadCapture(step) = press(ui, key) else {
        panic!("expected capture read");
    };
    start(ui, fixture.control.session(), step).unwrap();
}

async fn finish_page(fixture: &mut Fixture, ui: &mut Frontend) {
    let finished = ui.session_io.complete().await;
    session_io::apply(&mut fixture.control, ui, finished).unwrap();
}

fn rows(ui: &mut Frontend, width: u16) -> String {
    let (rows, _) = modal_rows(ui, None, width, 24);
    assert!(rows.iter().all(|row| row.width() <= usize::from(width)));
    rows.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn capture_inspector_pages_selects_exports_and_returns_to_exact_draft() {
    let mut fixture = Fixture::new();
    record(&fixture).await;
    let projection =
        ion_core::TranscriptProjection::from_session(&fixture.control.session().view().unwrap());
    let mut ui = Frontend {
        cwd: fixture.root.clone(),
        conversation: super::super::conversation::Conversation::history_page(projection),
        ..Frontend::default()
    };
    ui.editor.draft = "  unsent 🦀\n  draft  ".into();
    ui.editor.cursor = 2;
    let action = ui.key(
        KeyEvent::new(KeyCode::Char('o'), Modifiers::CONTROL),
        None,
        None,
    );
    assert!(matches!(action, Action::InspectOutput));
    evidence::open_latest_output(&fixture.control, &mut ui).unwrap();
    let late = ui.session_io.complete().await;
    let transcript = KeyEvent::new(KeyCode::Char('t'), Modifiers::ALT);
    ui.key(transcript, None, None);
    session_io::apply(&mut fixture.control, &mut ui, late).unwrap();
    assert!(ui.details.is_none() && ui.history_view.is_some());
    ui.key(transcript, None, None);

    evidence::open_latest_output(&fixture.control, &mut ui).unwrap();
    finish_page(&mut fixture, &mut ui).await;
    let detail = rows(&mut ui, 96);
    assert!(detail.contains("browse output"));
    assert!(matches!(press(&mut ui, KeyCode::Char('o')), Action::None));
    assert!(rows(&mut ui, 54).contains("stdout"));
    press(&mut ui, KeyCode::Down);
    step(&fixture, &mut ui, KeyCode::Enter);
    finish_page(&mut fixture, &mut ui).await;
    let screen = rows(&mut ui, 30);
    assert!(screen.contains("stderr") && screen.contains("partial"));
    assert!(screen.contains("Binary or non-UTF-8"));
    assert!(matches!(
        press(&mut ui, KeyCode::Char('s')),
        Action::SaveOutput
    ));
    super::super::output::start(&mut ui, fixture.control.session()).unwrap();
    finish_page(&mut fixture, &mut ui).await;
    let folder = std::fs::read_dir(&fixture.root)
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("ion-output-")
        })
        .unwrap()
        .path();
    assert_eq!(
        std::fs::read(folder.join("stderr-0.bin")).unwrap(),
        b"bad\x00\xff"
    );
    assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);

    press(&mut ui, KeyCode::Char('o'));
    press(&mut ui, KeyCode::Up);
    step(&fixture, &mut ui, KeyCode::Enter);
    finish_page(&mut fixture, &mut ui).await;
    assert!(rows(&mut ui, 96).contains("stdout · bytes 0..16382"));
    step(&fixture, &mut ui, KeyCode::Right);
    finish_page(&mut fixture, &mut ui).await;
    assert!(rows(&mut ui, 25).contains("🦀 SECOND PAGE"));
    assert!(rows(&mut ui, 96).contains("bytes 16382..16399 of 16399 · complete"));
    step(&fixture, &mut ui, KeyCode::Left);
    finish_page(&mut fixture, &mut ui).await;
    assert!(rows(&mut ui, 96).contains("bytes 0..16382"));

    // A read that finishes as Esc closes the viewer must leave detail and draft alone.
    step(&fixture, &mut ui, KeyCode::Right);
    let late = ui.session_io.complete().await;
    press(&mut ui, KeyCode::Esc);
    session_io::apply(&mut fixture.control, &mut ui, late).unwrap();
    assert_eq!(rows(&mut ui, 96), detail);
    press(&mut ui, KeyCode::Esc);
    assert!(ui.details.is_none());
    assert_eq!(
        (ui.editor.draft.as_str(), ui.editor.cursor),
        ("  unsent 🦀\n  draft  ", 2)
    );
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn live_inspector_browses_its_committed_capture_and_drops_a_closed_read() {
    let mut fixture = Fixture::new();
    record(&fixture).await;
    let projection =
        ion_core::TranscriptProjection::from_session(&fixture.control.session().view().unwrap());
    let mut ui = Frontend {
        conversation: super::super::conversation::Conversation::history_page(projection),
        ..Frontend::default()
    };
    let open_live = |ui: &mut Frontend| {
        ui.open_live_details(evidence::Select::Number(1));
        assert!(rows(ui, 96).contains("browse output"));
    };
    let start_browse = |ui: &mut Frontend, session: &Arc<Session>| {
        let Action::BrowseLiveOutput(occurrence) = press(ui, KeyCode::Char('o')) else {
            panic!("expected exact live capture lookup");
        };
        evidence::browse_live(ui, session, occurrence).unwrap();
        occurrence
    };

    open_live(&mut ui);
    let first = start_browse(&mut ui, fixture.control.session());
    let late = ui.session_io.complete().await;
    press(&mut ui, KeyCode::Esc);
    open_live(&mut ui);
    session_io::apply(&mut fixture.control, &mut ui, late).unwrap();
    let details = ui.details.as_ref().unwrap();
    assert!(matches!(details.source, Source::Live));
    assert!(details.capture.is_none());

    let occurrence = start_browse(&mut ui, fixture.control.session());
    assert_eq!(occurrence, first);
    finish_page(&mut fixture, &mut ui).await;
    let details = ui.details.as_ref().unwrap();
    assert!(matches!(&details.source, Source::Recorded(tool)
        if tool.activity.identity == TranscriptActivityIdentity::Tool(occurrence)));
    assert!(rows(&mut ui, 96).contains("Choose retained output"));
    step(&fixture, &mut ui, KeyCode::Enter);
    finish_page(&mut fixture, &mut ui).await;
    assert!(rows(&mut ui, 96).contains("stdout · bytes 0..16382"));
    fixture.control.shutdown().await;
}

#[tokio::test]
async fn capture_completion_cannot_follow_the_terminal_to_a_new_session() {
    let mut fixture = Fixture::new();
    record(&fixture).await;
    let mut ui = Frontend::default();
    let original = fixture.control.session().id();
    evidence::open(&fixture.control, &mut ui, evidence::Select::Number(1)).unwrap();
    finish_page(&mut fixture, &mut ui).await;
    press(&mut ui, KeyCode::Char('o'));
    step(&fixture, &mut ui, KeyCode::Enter);
    let late = ui.session_io.complete().await;

    fixture
        .control
        .start_binding(ion_app::BindingChange::NewSession)
        .unwrap();
    loop {
        if let ion_app::ControlUpdate::BindingFinished(finished) = fixture.control.next().await {
            assert!(finished.result.is_ok());
            break;
        }
    }
    assert_ne!(fixture.control.session().id(), original);
    session_io::apply(&mut fixture.control, &mut ui, late).unwrap();
    // Even before history refresh replaces the old inspector, no old bytes arrive.
    let Some(View::Read(reader)) = ui.details.as_ref().unwrap().capture.as_ref() else {
        panic!("capture viewer");
    };
    assert!(reader.page.is_none());
    fixture.control.shutdown().await;
}

#[test]
fn single_capture_opens_directly_and_controls_are_inert_at_narrow_widths() {
    assert!(matches!(
        View::open(1),
        (View::Read(_), Action::ReadCapture(Step::First))
    ));
    let bytes = "\t\u{1b}[2J\u{009b}32m\r界\u{202e}end".as_bytes().to_vec();
    let page = Page::new(ToolCapturePage {
        capture: ArtifactRef {
            id: Uuid::nil(),
            label: "stdout".into(),
            bytes: bytes.len() as u64,
            complete: true,
            sha256: String::new(),
        },
        page: ArtifactPage {
            offset: 0,
            bytes,
            next_offset: None,
        },
    });
    for width in 1..12 {
        let mut reader = Reader {
            page: Some(Page {
                text: page.text.clone(),
                ..page
            }),
            ..Reader::default()
        };
        let lines = reader.rows(width, 256).collect::<Vec<_>>();
        assert!(lines.iter().all(|line| line.width() <= width));
        let text = lines.iter().map(ToString::to_string).collect::<String>();
        assert!(text.starts_with("    �[2J�32m�"));
        assert!(!text.chars().any(char::is_control));
        assert!(!text.contains('\u{202e}'));
    }
}

#[test]
fn replaced_capture_rejects_the_late_read_token() {
    let mut reader = Reader::default();
    let id = Uuid::new_v4();
    reader.pending = Some(Pending {
        id,
        step: Step::First,
    });
    reader.finish(Uuid::new_v4(), Err(SessionError::StaleToolEvidence));
    assert!(reader.error.is_none());
    assert_eq!(reader.pending.as_ref().unwrap().id, id);
    reader.finish(id, Err(SessionError::InvalidArtifactRange));
    assert!(reader.error.unwrap().contains("out of range"));
    assert!(reader.pending.is_none());
}
