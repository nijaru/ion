use std::fmt::Write;

use ion_agent::SessionSettings;
use ion_ai::{ContentPart, Effort, Message, ModelId, ModelRef, ProviderId, Role, StopReason};
use ion_session::{ActiveTool, AttemptId, Entry, OccurrenceId, Record, ToolStatus, WallMs};

use super::*;
use crate::{Mode, Paint};

// Keep every row (including empty ones), the caret and graphemes. Style roles
// are asserted separately so the fixture reads like a terminal, not ANSI.
fn capture(app: &mut TuiApp, frames: &mut String, name: &str) {
    app.update_live(Paint::Stream);
    let layout = app.dock_layout();
    let frame = app.frame(&layout);
    let (w, h) = frame.size();
    writeln!(frames, "{name} {w}×{h} cursor={:?}", frame.cursor()).unwrap();
    for y in 0..usize::from(h) {
        let mut line = String::new();
        for x in 0..usize::from(w) {
            frame.push_cell(y * usize::from(w) + x, &mut line);
        }
        writeln!(frames, "│{}", line.trim_end()).unwrap();
    }
}

fn workflow(w: u16, h: u16, session: &ion_agent::Session) -> String {
    let mut app = TuiApp::new(w, h);
    app.set_mode(Mode::Fullscreen);
    app.session.snapshot.dir = "cart (main)".into();
    app.session.snapshot.settings = Some(SessionSettings {
        model: ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("qwen4-35b-a3b".into()),
        },
        effort: Some(Effort::High),
        cwd: "/cart".into(),
        context_window: Some(262_144),
        context_tokens: Some(4096),
        auto_compact: true,
        model_available: true,
        peer_id: None,
        quota: None,
        compaction_model: None,
        compaction_available: true,
    });
    use crate::ToolSetting::{CodeExec, FileSearch, Subagents};
    app.ui.catalog = session.catalog().clone();
    app.ui.editable_tools = vec![CodeExec, Subagents, FileSearch];
    app.ui.composer.remember("/settings".into()).unwrap();
    let turn = TurnId(1);
    let mut frames = String::new();
    let commit = |app: &mut TuiApp, seq, entry| {
        app.committed(
            &Record {
                seq: Seq(seq),
                entry,
            },
            false,
            &(),
        )
    };
    app.activate(turn);
    commit(
        &mut app,
        1,
        Entry::TurnStarted {
            turn,
            origin: Default::default(),
            key: None,
            wall_ms: WallMs(0),
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text(
                    "Keep cart totals nonnegative after discounts.".into(),
                )],
            },
        },
    );
    let tools = [
        ("read", serde_json::json!({"path":"cart.py"})),
        ("edit", serde_json::json!({"path":"cart.py"})),
        ("bash", serde_json::json!({"command":"python -m unittest"})),
    ];
    let assistant = |attempt, parts, stop| Entry::AssistantCommitted {
        facts: vec![],
        turn,
        attempt: AttemptId(attempt),
        input_rev: Seq(1),
        msg: Message {
            role: Role::Assistant,
            parts,
        },
        stop,
        usage: None,
        response_id: None,
    };
    let parts = tools
        .iter()
        .enumerate()
        .map(|(i, (name, args))| ContentPart::ToolCall {
            id: i.to_string(),
            name: (*name).into(),
            args: args.clone(),
            replay: None,
        })
        .collect();
    commit(&mut app, 2, assistant(1, parts, StopReason::ToolUse));
    let occ = |idx| OccurrenceId { seq: Seq(2), idx };
    let result = |idx: u16, text: &str| Entry::ToolResult {
        evidence: Default::default(),
        turn,
        occ: occ(idx),
        call_id: idx.to_string(),
        tool: tools[usize::from(idx)].0.into(),
        status: ToolStatus::Ok,
        model_view: text.into(),
        artifact: None,
        compact: None,
        scratch: None,
        images: vec![],
    };
    commit(&mut app, 3, result(0, "return subtotal - discount"));
    commit(
        &mut app,
        4,
        result(
            1,
            "@@ -2 +2 @@\n-    return subtotal - discount\n+    return max(0, subtotal - discount)",
        ),
    );
    app.live(
        turn,
        Seq(4),
        LiveTail {
            active_tools: vec![ActiveTool {
                occ: Some(occ(2)),
                ..ActiveTool::new("bash: python -m unittest")
            }],
            ..LiveTail::default()
        },
    );
    app.ui.composer.insert("Add a boundary test");
    capture(&mut app, &mut frames, "Running");
    commit(&mut app, 5, result(2, "2 tests passed"));
    commit(
        &mut app,
        6,
        assistant(
            2,
            vec![ContentPart::Text(
                "Clamped the total in `cart.py`. **Both tests passed.**".into(),
            )],
            StopReason::EndTurn,
        ),
    );
    app.notice(ion_agent::Notice::TurnSettled {
        turn,
        continuation: None,
        rev: Seq(6),
        outcome: ion_session::TurnOutcome::Completed,
    })
    .unwrap();
    capture(&mut app, &mut frames, "Conversation");
    key(&mut app, Key::Ctrl('r'));
    capture(&mut app, &mut frames, "Recall");
    key(&mut app, Key::Escape);
    app.ui.composer.take();
    key(&mut app, Key::Ctrl('l'));
    let mut catalog = crate::ModelCatalog::default();
    catalog.agents.insert("peer".into());
    catalog.default_model = Some("local/qwen4-35b-a3b".into());
    catalog.saved.push("local/small".into());
    for (id, context, available) in [
        ("local/qwen4-35b-a3b", Some(262_144), true),
        ("local/small", Some(64_000), true),
        ("peer/long-context", Some(1_000_000), true),
        ("remote/offline", None, false),
    ] {
        catalog.rows.push(crate::PickerRow {
            id: id.into(),
            label: id.into(),
            available,
        });
        catalog.facts.entry(id.into()).or_default().context = context;
    }
    app.model_rows(
        &(),
        app.models_request().unwrap(),
        Ok(catalog),
        Some(Ok(())),
    );
    capture(&mut app, &mut frames, "Model picker");
    key(&mut app, Key::Escape);
    burst(&mut app, b"/settings\r");
    capture(&mut app, &mut frames, "Settings");
    if w <= 42 {
        key(&mut app, Key::Escape);
        app.session.snapshot.access = Some(ion_harness::Access::ReadOnly);
        app.activate(TurnId(2));
        app.queue_prompt("Keep the tests".into(), true);
        app.ui.composer.insert("Check edge cases");
        app.ui.status = Some("Write failed: read-only".into());
        app.session.usage.cost_usd = 0.25;
        app.session.usage.tps = Some(110.0);
        app.ui.status_options.show_tps = true;
        capture(&mut app, &mut frames, "Read-only with unsent work");
    }
    frames
}

async fn search_session() -> ion_agent::Session {
    ion_agent::Runtime::builder(
        ion_agent::ScriptedProvider::new([]),
        ModelRef {
            provider: ProviderId("local".into()),
            model: ModelId("test".into()),
        },
    )
    .tools(ion_harness::file_search_tools())
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap()
}

#[tokio::test]
async fn coding_workflow_frames() {
    let session = search_session().await;
    for (w, h, expected) in [
        (22, 18, include_str!("frames/22x18.txt")),
        (42, 24, include_str!("frames/42x24.txt")),
        (48, 17, include_str!("frames/48x17.txt")),
        (100, 30, include_str!("frames/100x30.txt")),
        (120, 36, include_str!("frames/120x36.txt")),
    ] {
        let actual = workflow(w, h, &session);
        if actual != expected {
            let line = actual
                .lines()
                .zip(expected.lines())
                .take_while(|(a, b)| a == b)
                .count()
                + 1;
            panic!("{w}×{h} changed at line {line}. Rendered frames:\n{actual}");
        }
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn tool_toggles_follow_publication_not_staging_or_display_preferences() {
    let session = search_session().await;
    // The host can change the live session without a corresponding UI action.
    // Neither restoring display preferences nor staging tools should change a toggle.
    let mut app = TuiApp::new(80, 24);
    app.ui.catalog = session.catalog().clone();
    app.ui.editable_tools.push(crate::ToolSetting::FileSearch);
    let prefs = app.ui_prefs();
    let file_search = super::super::commands::Setting::Tool(crate::ToolSetting::FileSearch);
    session.stage_tools(ion_agent::ToolCatalog::default());
    app.change_setting(file_search, Some(true));
    assert_eq!(app.next_action(), None);
    session
        .set_tools_enabled(ion_harness::file_search_tools(), false)
        .await
        .unwrap();
    app.apply_ui_prefs(prefs);
    app.change_setting(file_search, None);
    assert_eq!(
        app.next_action(),
        Some(crate::Action::SetTool(crate::ToolSetting::FileSearch, true))
    );
    session.close().await.unwrap();
}
