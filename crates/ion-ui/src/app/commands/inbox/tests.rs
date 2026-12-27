#![allow(clippy::unwrap_used)]

use ion_agent::PreToolCall;
use ion_session::{OccurrenceId, Seq, SessionId, TurnId};
use serde_json::json;

use super::*;

fn request(kind: RequestKind) -> Arc<HumanRequest> {
    Arc::new(HumanRequest {
        id: Uuid::now_v7(),
        session: SessionId("task".into()),
        cwd: "/workspace/with spaces/\u{202e}end".into(),
        turn: TurnId(1),
        kind,
    })
}

#[test]
fn narrow_review_preserves_each_argument_and_distinguishes_literal_escapes() {
    let spaces = " ".repeat(500);
    let command = format!("printf \\u{{202e}}\u{202e}\n\x1b{spaces}tail");
    let request = request(RequestKind::Approval {
        reason: "Review Bash invocation".into(),
        call: PreToolCall {
            origin: ion_agent::ToolOrigin::Proposed,
            turn: TurnId(1),
            idx: 0,
            call_id: "a".into(),
            parent: None,
            tool: "bash".into(),
            args: json!({
                "command": command, "stdin": "\u{202e}\\u{202e}", "stop": false
            }),
        },
    });
    let mut app = TuiApp::new(24, 8);
    app.set_mode(crate::Mode::Fullscreen);
    app.inbox.pending.push(request.clone());
    app.show_request(request.id);
    let mut shown = String::new();
    loop {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let menu = app.menu.as_ref().unwrap();
        let view = &menu.request;
        assert!(menu.picker.selected().is_none() && view.page > 0);
        let screen: String = frame.cells().iter().map(|c| c.ch).collect();
        for line in view.lines.iter().skip(view.top).take(view.page) {
            assert!(screen.contains(line), "{line:?} missing in {screen:?}");
        }
        if view.top + view.page == view.len() {
            for line in &view.lines {
                shown.push_str(line.trim_end_matches('↪'));
            }
            break;
        }
        let top = view.top;
        app.key(Key::Down);
        assert!(app.menu.as_ref().unwrap().picker.selected().is_none());
        assert!(app.menu.as_ref().unwrap().request.top > top);
    }
    app.key(Key::Down);
    assert_eq!(
        app.menu.as_ref().unwrap().picker.selected().unwrap().id,
        Choice::Allow
    );
    app.step(crate::TermEvent::MouseWheel(-1), None).unwrap();
    assert!(app.menu.as_ref().unwrap().picker.selected().is_none());
    assert!(shown.contains(r#"Workspace: "/workspace/with spaces/\u{202e}end""#));
    assert!(shown.contains(&format!("Command: {command:?}")));
    assert!(shown.contains(r#"Arg "stdin": "\u{202e}\\u{202e}""#));
    assert!(shown.contains(r#"Arg "stop": false"#));
}

#[test]
fn cancelled_reply_keeps_focus_until_escape() {
    let question = request(RequestKind::Question {
        at: OccurrenceId {
            seq: Seq(1),
            idx: 0,
        },
        text: "Choose".into(),
    });
    let mut app = TuiApp::new(60, 16);
    app.composer.insert("ordinary draft");
    app.inbox.pending.push(question.clone());
    app.show_inbox();
    app.show_request(question.id);
    app.key(Key::Char('a'));
    app.refresh_inbox(None);
    app.key(Key::Char('b'));
    app.step(crate::TermEvent::Paste("buffered".into()), None)
        .unwrap();
    app.key(Key::Enter);
    let menu = app.menu.as_ref().unwrap();
    assert_eq!(menu.query, "a");
    assert!(menu.warning.as_deref().unwrap().contains("Request closed"));
    app.key(Key::Escape);
    assert_eq!(app.menu.as_ref().unwrap().kind, MenuKind::Inbox);
    assert!(app.inbox.drafts.is_empty());
    assert_eq!(app.composer.text(), "ordinary draft");
}
