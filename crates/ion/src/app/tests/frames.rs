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

fn workflow(w: u16, h: u16) -> String {
    let mut app = TuiApp::new(w, h);
    app.set_mode(Mode::Fullscreen);
    app.session.dir = "cart (main)".into();
    app.session.settings = Some(SessionSettings {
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
        quota: None,
        compaction_model: None,
        compaction_available: true,
    });
    app.code_exec_locked = false;
    app.subagents_locked = false;
    app.file_search = Some(true);
    app.file_search_locked = false;
    app.composer.remember("/settings".into()).unwrap();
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
        turn,
        occ: occ(idx),
        call_id: idx.to_string(),
        tool: tools[usize::from(idx)].0.into(),
        status: ToolStatus::Ok,
        model_view: text.into(),
        artifact: None,
        compact: None,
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
    app.composer.insert("Add a boundary test");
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
    app.composer.take();
    burst(&mut app, b"/settings\r");
    capture(&mut app, &mut frames, "Settings");
    frames
}

#[test]
fn coding_workflow_frames() {
    for (w, h, expected) in [
        (48, 17, include_str!("frames/48x17.txt")),
        (100, 30, include_str!("frames/100x30.txt")),
        (120, 36, include_str!("frames/120x36.txt")),
    ] {
        let actual = workflow(w, h);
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
}
