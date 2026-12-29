#![allow(clippy::unwrap_used)]

use ion_agent::PreToolCall;
use ion_session::{OccurrenceId, Seq, SessionId, TurnId};
use serde_json::json;

use super::*;

fn prompt(kind: RequestKind) -> Prompt {
    Prompt {
        host: DecisionInbox::default(),
        draft: String::new(),
        warning: None,
        request: Arc::new(HumanRequest {
            id: Uuid::now_v7(),
            session: SessionId("task".into()),
            cwd: "/workspace/with spaces/\u{202e}end".into(),
            turn: TurnId(1),
            kind,
        }),
    }
}

fn question() -> Prompt {
    prompt(RequestKind::Question {
        at: OccurrenceId {
            seq: Seq(1),
            idx: 0,
        },
        text: "Choose".into(),
    })
}

#[test]
fn narrow_review_preserves_each_argument_and_distinguishes_literal_escapes() {
    let spaces = " ".repeat(500);
    let command = format!("printf \\u{{202e}}\u{202e}\n\x1b{spaces}tail");
    let request = prompt(RequestKind::Approval {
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
    app.set_prompt(Some(request));
    app.key(RESPOND);
    let mut shown = String::new();
    loop {
        let layout = app.dock_layout();
        let frame = app.frame(&layout);
        let menu = app.session.menu.as_ref().unwrap();
        let view = &menu.screen.request().unwrap().view;
        assert!(menu.picker.selected().is_none() && view.page > 0);
        let screen: String = frame.cells().iter().map(|c| c.ch).collect();
        for (_, line) in view.lines.iter().skip(view.top).take(view.page) {
            assert!(screen.contains(line), "{line:?} missing in {screen:?}");
        }
        if view.top + view.page == view.len() {
            for (_, line) in &view.lines {
                shown.push_str(line.trim_end_matches('↪'));
            }
            break;
        }
        let top = view.top;
        app.key(Key::Down);
        assert!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .is_none()
        );
        assert!(
            app.session
                .menu
                .as_ref()
                .unwrap()
                .screen
                .request()
                .unwrap()
                .view
                .top
                > top
        );
    }
    app.key(Key::Down);
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.picker.selected().unwrap().id, Choice::Deny);
    let anchor = menu.screen.request().unwrap().view.anchor;
    assert!(anchor > 0);
    app.key(Key::Down);
    assert_eq!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .unwrap()
            .id,
        Choice::Allow
    );
    for width in [40, 24] {
        app.resize(width, 8);
        let layout = app.dock_layout();
        app.frame(&layout);
        let menu = app.session.menu.as_ref().unwrap();
        assert!(menu.picker.selected().is_none());
        let view = &menu.screen.request().unwrap().view;
        let row = view.lines.partition_point(|line| line.0 <= anchor) - 1;
        assert!((view.top..view.top + view.page).contains(&row));
    }
    app.key(Key::Down);
    app.step(crate::TermEvent::MouseWheel(-1), None).unwrap();
    assert!(
        app.session
            .menu
            .as_ref()
            .unwrap()
            .picker
            .selected()
            .is_none()
    );
    assert!(shown.contains(r#"Workspace: "/workspace/with spaces/\u{202e}end""#));
    assert!(shown.contains(&format!("Command: {command:?}")));
    assert!(shown.contains(r#"Arg "stdin": "\u{202e}\\u{202e}""#));
    assert!(shown.contains(r#"Arg "stop": false"#));
}

#[test]
fn arrival_does_not_redirect_menu_input_or_queued_draft_keys() {
    use crate::TermEvent;

    let mut app = TuiApp::new(80, 24);
    app.key(RESPOND);
    assert!(app.session.menu.is_none());
    app.search_prompts();
    app.key(Key::Char('h'));
    app.set_prompt(Some(question()));
    app.key(RESPOND);
    app.key(Key::Char('i'));
    let menu = app.session.menu.as_ref().unwrap();
    assert!(matches!(menu.screen, MenuScreen::Prompts));
    assert_eq!(menu.query, "hi");
    app.key(CANCEL);
    app.refresh_decision(None);

    let mut burst = "typing"
        .chars()
        .map(|c| TermEvent::Key(Key::Char(c)))
        .collect();
    app.set_prompt(Some(question()));
    app.input(&mut burst).unwrap();
    assert_eq!(app.ui.composer.text(), "typing");
    assert!(app.session.menu.is_none());
    app.key(RESPOND);
    assert!(app.session.menu.as_ref().unwrap().query.is_empty());
}

#[test]
fn question_reflow_keeps_the_same_source() {
    let mut app = TuiApp::new(60, 12);
    let mut prompt = question();
    if let RequestKind::Question { text, .. } = &mut Arc::get_mut(&mut prompt.request).unwrap().kind
    {
        *text = "a long question ".repeat(100);
    }
    app.set_prompt(Some(prompt));
    app.key(RESPOND);
    let layout = app.dock_layout();
    app.frame(&layout);
    app.key(Key::PageDown);
    let view = |app: &TuiApp| {
        let view = &app
            .session
            .menu
            .as_ref()
            .unwrap()
            .screen
            .request()
            .unwrap()
            .view;
        (view.lines[view.top].0, view.lines[view.top + 1].0)
    };
    let (at, _) = view(&app);
    assert!(at > 0);
    app.resize(31, 12);
    let layout = app.dock_layout();
    app.frame(&layout);
    let (start, next) = view(&app);
    assert!((start..next).contains(&at));
}

#[test]
fn question_rejects_control_pastes_without_rewriting_the_reply() {
    let mut app = TuiApp::new(60, 12);
    app.set_prompt(Some(question()));
    app.key(RESPOND);
    app.key(Key::Char('a'));
    for text in ["b\nc", "b\tc", "b\rc"] {
        app.step(crate::TermEvent::Paste(text.into()), None)
            .unwrap();
        let menu = app.session.menu.as_ref().unwrap();
        assert_eq!(menu.query, "a");
        assert!(menu.warning.as_deref().unwrap().contains("one line"));
    }
    app.step(crate::TermEvent::Paste("b\u{a0}c".into()), None)
        .unwrap();
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "ab\u{a0}c");
    assert!(menu.warning.is_none());
}

#[test]
fn parking_a_reply_keeps_the_discarded_paste_guard_until_an_edit() {
    let mut app = TuiApp::new(60, 16);
    app.set_prompt(Some(question()));
    app.key(RESPOND);
    app.key(Key::Char('a'));
    app.step(crate::TermEvent::Paste("x".repeat(4096)), None)
        .unwrap();
    app.key(Key::Escape);
    app.key(RESPOND);
    app.render(
        std::time::Instant::now(),
        &mut crate::ShadowDiff::new(Vec::new()),
    )
    .unwrap();
    app.key(Key::Enter);
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "a");
    assert!(
        menu.warning
            .as_ref()
            .unwrap()
            .contains("edit before sending")
    );
    app.key(Key::Char('b'));
    assert!(app.session.menu.as_ref().unwrap().warning.is_none());
}

#[test]
fn cancelled_reply_keeps_focus_until_escape() {
    let mut app = TuiApp::new(60, 16);
    app.ui.composer.insert("ordinary draft");
    app.set_prompt(Some(question()));
    app.key(RESPOND);
    app.key(Key::Char('a'));
    let replacement = question();
    let id = replacement.id();
    app.set_prompt(Some(replacement));
    app.key(Key::Char('b'));
    app.step(crate::TermEvent::Paste("buffered".into()), None)
        .unwrap();
    app.key(Key::Enter);
    let menu = app.session.menu.as_ref().unwrap();
    assert_eq!(menu.query, "a");
    assert!(menu.warning.as_deref().unwrap().contains("Request closed"));
    app.key(Key::Escape);
    assert!(app.session.menu.is_none());
    assert_eq!(app.ui.composer.text(), "ordinary draft");
    app.key(RESPOND);
    let menu = app.session.menu.as_ref().unwrap();
    assert!(matches!(&menu.screen, MenuScreen::Question(r) if r.id == id));
    assert!(menu.query.is_empty());
}
