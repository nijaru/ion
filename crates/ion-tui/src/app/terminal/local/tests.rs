use super::*;
use ion_runtime::{ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider, StopReason};

#[tokio::test]
async fn memory_lag_replays_committed_items_and_keeps_draft() {
    let responses = (0..66).map(|i| Response {
        parts: vec![ContentPart::Text(format!("answer {i}"))],
        stop: StopReason::EndTurn,
        response_id: None,
        usage: None,
    });
    let rt = Runtime::builder(
        ScriptedProvider::new(responses),
        ModelRef {
            model: ModelId("model".into()),
            provider: ProviderId("test".into()),
        },
    )
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    let mut obs = s.observe();
    let mut app = TuiApp::new(80, 24);
    app.composer.insert("draft");
    for i in 0..66 {
        s.prompt(format!("prompt {i}")).await.unwrap();
    }
    let notice = obs.recv().await.unwrap();
    assert!(matches!(notice, Notice::Lagged { .. }));
    app.notice(notice).unwrap();
    let mut snapshot = None;
    loop {
        let page = replay::read(&s, snapshot, app.transcript.rev())
            .await
            .unwrap();
        snapshot = replay::apply(&mut app, page);
        if snapshot.is_none() {
            break;
        }
    }
    assert_eq!(app.transcript.rev(), s.status().await.unwrap().0);
    assert_eq!(app.transcript.items().len(), 132);
    assert_eq!(app.composer.text(), "draft");
    assert!(app.active.is_none());
    s.close().await.unwrap();
}

#[tokio::test]
async fn slash_resume_recovers_a_passive_reopened_turn() {
    use ion_core::{Event, Journal, SessionId, SqliteJournal, TurnMachine, WallMs};

    let rt = Runtime::builder(
        ScriptedProvider::new([Response {
            parts: vec![ContentPart::Text("recovered".into())],
            stop: StopReason::EndTurn,
            response_id: None,
            usage: None,
        }]),
        ModelRef {
            model: ModelId("model".into()),
            provider: ProviderId("test".into()),
        },
    )
    .build()
    .unwrap();
    let dir = std::env::temp_dir().join(format!("ion-tui-resume-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("journal.db");
    let mut db = SqliteJournal::open_new(&path, SessionId("resume".into())).unwrap();
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![ContentPart::Text("saved".into())],
            },
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(step.plan.unwrap()).unwrap();
    let turn = db.head().unwrap().active.unwrap().turn;
    drop(db);

    let session = rt.open_existing(&path).await.unwrap();
    let mut app = TuiApp::new(80, 24);
    open_status(&session, &mut app).await.unwrap();
    assert!(app.passive);
    assert_eq!(app.active, Some(turn));
    let mut out = ShadowDiff::new(Vec::new());
    app.render(Instant::now(), &mut out).unwrap();
    let frame = out.shadow().unwrap();
    let screen: String = frame.cells().iter().map(|cell| cell.ch).collect();
    assert!(screen.contains("Interrupted turn paused; type /resume to recover"));
    app.composer.insert("/resume");
    app.key(crate::Key::Enter);
    let act = app.next_action().unwrap();
    assert_eq!(act, Action::Resume);
    let (act, res) = execute(&session, act).await;
    assert!(matches!(res, Ok(Some(id)) if id == turn));
    completed(&mut app, act, res).unwrap();
    assert!(!app.passive);
    assert_eq!(
        session.wait(turn).await.unwrap().outcome,
        ion_core::TurnOutcome::Completed
    );
    session.close().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn passive_interrupt_keeps_the_turn_visible() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.stopping = true;
    completed(
        &mut app,
        Action::Interrupt,
        Err(RuntimeError::PassiveTurn(turn)),
    )
    .unwrap();
    assert_eq!(app.active, Some(turn));
    assert!(!app.stopping);
    assert!(app.passive);
}

#[test]
fn a_large_rejected_prompt_is_recallable_without_displacing_the_draft() {
    let mut app = TuiApp::new(80, 24);
    app.composer.insert("draft");
    let turn = TurnId(1);
    let text = "x".repeat(600 * 1024);
    completed(
        &mut app,
        Action::Submit {
            intent: Intent::Steer(turn),
            text: text.clone(),
        },
        Err(RuntimeError::PassiveTurn(turn)),
    )
    .unwrap();
    assert_eq!(app.composer.text(), "draft");
    assert!(
        app.status
            .as_deref()
            .unwrap()
            .starts_with("Prompt saved in history (↑ to recall)")
    );
    app.key(crate::Key::Up);
    app.key(crate::Key::Up);
    assert_eq!(app.composer.text(), text);
    app.key(crate::Key::Ctrl('e'));
    app.key(crate::Key::Down);
    assert_eq!(app.composer.text(), "draft");
}

#[test]
fn stopping_restores_all_followups_with_the_original_draft() {
    for key in [crate::Key::Escape, crate::Key::Ctrl('c')] {
        let mut app = TuiApp::new(80, 24);
        let turn = TurnId(1);
        app.activate(turn);
        for text in ["first", "second"] {
            app.composer.insert(text);
            app.key(crate::Key::AltEnter);
        }
        app.composer.insert("draft");
        app.key(key);
        let act = app.next_action().unwrap();
        assert_eq!(act, Action::Interrupt);
        app.settle(turn);
        completed(&mut app, act, Ok(None)).unwrap();
        assert_eq!(app.next_action(), None);
        assert_eq!(app.composer.text(), "first\n\nsecond\n\ndraft");
        assert_eq!(
            app.status.as_deref(),
            Some("Stopped — queued prompts restored")
        );
    }
}

#[test]
fn followups_wait_for_turn_and_compaction_to_finish() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    app.notice(Notice::Compacting(true)).unwrap();
    app.composer.insert("next");
    app.key(crate::Key::AltEnter);
    assert_eq!(app.next_action(), None);
    app.notice(Notice::TurnSettled {
        turn,
        outcome: ion_core::TurnOutcome::Completed,
    })
    .unwrap();
    assert_eq!(app.next_action(), None);
    app.notice(Notice::Compacting(false)).unwrap();
    assert_eq!(
        app.next_action(),
        Some(Action::Submit {
            intent: Intent::FollowUp,
            text: "next".into()
        })
    );
}

#[test]
fn settlement_after_the_last_commit_repaints_working_status() {
    let mut app = TuiApp::new(80, 24);
    let turn = TurnId(1);
    app.activate(turn);
    let now = Instant::now();
    let mut out = ShadowDiff::new(Vec::<u8>::new());
    app.render(now, &mut out).unwrap();
    let status = |out: &ShadowDiff<Vec<u8>>| -> String {
        out.shadow()
            .unwrap()
            .cells()
            .iter()
            .map(|cell| cell.ch)
            .collect()
    };
    assert!(status(&out).contains("Working"));
    app.notice(Notice::TurnSettled {
        turn,
        outcome: ion_core::TurnOutcome::Completed,
    })
    .unwrap();
    app.render(now, &mut out).unwrap();
    assert!(!status(&out).contains("Working"));
}
