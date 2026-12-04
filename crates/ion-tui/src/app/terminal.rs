#[cfg(unix)]
mod tty;

#[cfg(windows)]
#[path = "terminal/windows.rs"]
mod tty;

#[cfg(any(unix, windows))]
mod replay;

#[cfg(any(unix, windows))]
mod local {
    use std::{
        collections::VecDeque,
        future::pending,
        time::{Duration, Instant},
    };

    use ion_core::{MachineError, RecoveryProof, TurnId};
    use ion_runtime::{Notice, RuntimeError, Session};
    use ion_wire::{ContentPart, Message, Role};
    use tokio::time::MissedTickBehavior;

    use super::replay;
    use super::tty::{self, Terminal, shutdown};
    use crate::{Action, Intent, Mode, ShadowDiff, TuiApp, TuiError};

    pub async fn run_terminal_with_mode(session: &Session, mode: Mode) -> Result<(), TuiError> {
        let mut observer = session.observe();
        let signal = shutdown()?;
        tokio::pin!(signal);
        let mut tty = Terminal::open()?;
        let (w, h) = tty.size();
        let mut app = TuiApp::new(w, h);
        app.set_mode(mode);
        open_status(session, &mut app).await?;
        let mut replay = Some(Box::pin(replay::read(session, None, app.transcript.rev())));
        let mut out = ShadowDiff::with_modes(tty.output()?, tty.modes());
        out.probe_geometry(Terminal::probe);
        let mut events = VecDeque::new();
        let mut tick = tokio::time::interval(Duration::from_millis(8));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut command = None;
        loop {
            let now = Instant::now();
            let open = tty.read(now, &mut events)?;
            app.input(&mut events)?;
            if command.is_none() {
                while let Some(action) = app.next_action() {
                    match action {
                        Action::Exit => return Ok(()),
                        Action::Submit {
                            intent: Intent::FollowUp,
                            text,
                        } if app.active.is_some() => {
                            app.follow_ups.push_back(text);
                            app.scheduler.immediate();
                        }
                        action => {
                            app.stopping |= action == Action::Interrupt && app.active.is_some();
                            app.scheduler.immediate();
                            command = Some(Box::pin(execute(session, action)));
                            break;
                        }
                    }
                }
            }
            if open {
                match app.render(now, &mut out) {
                    Ok(_) => {}
                    Err(TuiError::Io(err)) if tty::disconnected(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
            } else if events.is_empty() && command.is_none() {
                return Ok(());
            }

            tokio::select! {
                res = &mut signal => return res.map_err(TuiError::from),
                page = async {
                    match &mut replay {
                        Some(read) => read.await,
                        None => pending().await,
                    }
                } => {
                    let next = replay::apply(&mut app, page?);
                    replay = next.map(|snapshot| {
                        Box::pin(replay::read(session, Some(snapshot), app.transcript.rev()))
                    });
                }
                notice = observer.recv(), if replay.is_none() => {
                    let Some(notice) = notice else { return Err(RuntimeError::Closed.into()) };
                    let lagged = matches!(notice, Notice::Lagged { .. });
                    app.notice(notice)?;
                    if lagged {
                        observer = session.observe();
                        replay = Some(Box::pin(replay::read(session, None, app.transcript.rev())));
                    }
                }
                (action, res) = async {
                    match &mut command {
                        Some(cmd) => cmd.await,
                        None => pending().await,
                    }
                } => {
                    command = None;
                    completed(&mut app, action, res)?;
                }
                _ = tick.tick() => {}
            }
        }
    }

    async fn open_status(session: &Session, app: &mut TuiApp) -> Result<(), RuntimeError> {
        let st = session.status_detail().await?;
        app.passive = st.passive;
        if let Some(turn) = st.active_turn {
            app.activate(turn);
        }
        Ok(())
    }

    async fn resume(session: &Session) -> Result<Option<TurnId>, RuntimeError> {
        let st = session.status_detail().await?;
        match (st.passive, st.active_turn, st.generation) {
            (true, Some(turn), Some(generation)) => {
                session
                    .resume(RecoveryProof::CustodyLost {
                        session_id: session.id().clone(),
                        turn,
                        generation,
                    })
                    .await
            }
            _ => Ok(None),
        }
    }

    async fn execute(
        session: &Session,
        action: Action,
    ) -> (Action, Result<Option<TurnId>, RuntimeError>) {
        let res = match &action {
            Action::Submit { intent, text } => {
                let msg = Message {
                    role: Role::User,
                    parts: vec![ContentPart::Text(text.clone())],
                };
                let res = match intent {
                    Intent::Steer(turn) => session.steer(*turn, None, msg).await,
                    Intent::Start | Intent::FollowUp => session.submit(msg).await,
                };
                res.map(|adm| Some(adm.turn()))
            }
            Action::Interrupt => session.interrupt().await.and_then(|report| {
                if report.cleanup_errors.is_empty() {
                    Ok(None)
                } else {
                    Err(RuntimeError::Tool(ion_runtime::ToolError::Cleanup(
                        report.cleanup_errors.join("\n"),
                    )))
                }
            }),
            Action::Resume => resume(session).await,
            Action::Exit => Ok(None),
        };
        (action, res)
    }

    fn completed(
        app: &mut TuiApp,
        action: Action,
        res: Result<Option<TurnId>, RuntimeError>,
    ) -> Result<(), TuiError> {
        app.scheduler.immediate();
        match (action, res) {
            (Action::Resume, Ok(turn)) => {
                app.passive = false;
                app.stopping = false;
                if let Some(turn) = turn {
                    app.admitted(turn);
                } else {
                    app.status = Some("No paused turn to recover");
                }
            }
            (_, Ok(Some(turn))) => app.admitted(turn),
            (Action::Interrupt, Ok(None)) => app.stopping = false,
            (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
                app.stopping = false;
                app.passive = true;
            }
            (Action::Submit { text, .. }, Err(RuntimeError::PassiveTurn(turn))) => {
                app.activate(turn);
                app.passive = true;
                app.restore(text, "Prompt saved; type /resume to recover");
            }
            (
                Action::Submit { intent, text },
                Err(RuntimeError::Machine(MachineError::TurnActive(turn))),
            ) => {
                app.activate(turn);
                if intent == Intent::FollowUp {
                    app.follow_ups.push_front(text);
                } else {
                    app.restore(text, "A turn is already active. Prompt saved");
                }
            }
            (
                Action::Submit {
                    intent: Intent::Steer(turn),
                    text,
                },
                Err(RuntimeError::Machine(MachineError::StaleTurn { active, .. })),
            ) => {
                app.settle(turn);
                if let Some(turn) = active {
                    app.activate(turn);
                }
                app.restore(text, "Target turn ended. Prompt saved");
            }
            (
                Action::Submit {
                    intent: Intent::Steer(_),
                    text,
                },
                Err(RuntimeError::Machine(MachineError::InvalidEvent(s))),
            ) if s == "turn is stopping" => {
                app.restore(text, "Target turn is stopping. Prompt saved");
            }
            (_, Err(err)) => return Err(err.into()),
            (_, Ok(None)) => {}
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use ion_runtime::{
            ModelId, ModelRef, ProviderId, Response, Runtime, ScriptedProvider, StopReason,
        };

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
    }
}

#[cfg(any(unix, windows))]
pub use local::run_terminal_with_mode;

pub async fn run_terminal(session: &ion_runtime::Session) -> Result<(), crate::TuiError> {
    run_terminal_with_mode(session, crate::Mode::Inline).await
}

#[cfg(not(any(unix, windows)))]
pub async fn run_terminal_with_mode(
    _session: &ion_runtime::Session,
    _mode: crate::Mode,
) -> Result<(), crate::TuiError> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Ion requires a supported terminal",
    )
    .into())
}
