#[cfg(unix)]
mod tty;

#[cfg(windows)]
#[path = "terminal/windows.rs"]
mod tty;

#[cfg(any(unix, windows))]
mod local {
    use std::{
        collections::VecDeque,
        future::pending,
        time::{Duration, Instant},
    };

    use ion_core::{MachineError, SqliteHistory, TurnId};
    use ion_runtime::{Notice, RuntimeError, Session};
    use ion_wire::{ContentPart, Message, Role};
    use tokio::time::MissedTickBehavior;

    use super::super::Cursor;
    use super::tty::{self, Terminal, shutdown};
    use crate::{Action, Intent, Mode, ShadowDiff, TuiApp, TuiError};

    pub async fn run_terminal_with_mode(session: &Session, mode: Mode) -> Result<(), TuiError> {
        let mut observer = session.observe();
        let history = match session.history() {
            Ok(history) => Some(history),
            Err(RuntimeError::InvalidConfig(_)) => None,
            Err(err) => return Err(err.into()),
        };
        let signal = shutdown()?;
        tokio::pin!(signal);
        let mut tty = Terminal::open()?;
        let (w, h) = tty.size();
        let mut app = TuiApp::new(w, h);
        app.set_mode(mode);
        if let Some(history) = &history {
            replay(&mut app, history)?;
        } else {
            replay_memory(&mut app, session).await?;
        }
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
                notice = observer.recv() => {
                    let Some(notice) = notice else { return Err(RuntimeError::Closed.into()) };
                    if matches!(notice, Notice::Lagged { .. }) {
                        app.notice(notice)?;
                        if let Some(history) = &history {
                            observer = session.observe();
                            replay(&mut app, history)?;
                        } else {
                            observer = session.observe();
                            replay_memory(&mut app, session).await?;
                        }
                    } else {
                        app.notice(notice)?;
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
            (_, Ok(Some(turn))) => app.admitted(turn),
            (Action::Interrupt, Ok(None)) => app.stopping = false,
            (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
                app.stopping = false;
                app.status = Some("Turn paused after interruption");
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

    async fn replay_memory(app: &mut TuiApp, session: &Session) -> Result<(), TuiError> {
        let (through, _) = session.status().await?;
        while app.transcript.rev() < through {
            let after = app.transcript.rev();
            let page = session.page(after, 256).await?;
            for rec in page.iter().take_while(|rec| rec.seq <= through) {
                app.committed(rec);
            }
            if app.transcript.rev() == after {
                return Err(
                    std::io::Error::other("committed memory history has a revision gap").into(),
                );
            }
        }
        app.observed = Cursor {
            turn: app.active,
            rev: app.transcript.rev(),
        };
        Ok(())
    }

    fn replay(app: &mut TuiApp, history: &SqliteHistory) -> Result<(), TuiError> {
        replay_committed(app, history)?;
        app.observed = Cursor {
            turn: app.active,
            rev: app.transcript.rev(),
        };
        Ok(())
    }

    fn replay_committed(app: &mut TuiApp, history: &SqliteHistory) -> Result<(), TuiError> {
        let rev = history.rev()?;
        while app.transcript.rev() < rev {
            let after = app.transcript.rev();
            let records = history.page(after, 256)?;
            for rec in records.iter().take_while(|rec| rec.seq <= rev) {
                app.committed(rec);
            }
            if app.transcript.rev() == after {
                return Err(
                    std::io::Error::other("committed disk history has a revision gap").into(),
                );
            }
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
            replay_memory(&mut app, &s).await.unwrap();
            assert_eq!(app.transcript.rev(), s.status().await.unwrap().0);
            assert_eq!(app.transcript.items().len(), 132);
            assert_eq!(app.composer.text(), "draft");
            assert!(app.active.is_none());
            s.close().await.unwrap();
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
            assert_eq!(app.status, Some("Turn paused after interruption"));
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
