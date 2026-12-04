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
            observer = session.observe();
            replay_committed(&mut app, history)?;
        }
        let mut out = ShadowDiff::with_modes(tty.output()?, tty.modes());
        out.probe_geometry(Terminal::probe);
        let mut events = VecDeque::new();
        let mut tick = tokio::time::interval(Duration::from_millis(8));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut command = None;
        let mut recover = None;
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
                            replay(&mut app, history)?;
                            observer = session.observe();
                            replay_committed(&mut app, history)?;
                        } else if let Some(turn) = app.active {
                            recover = Some(Box::pin(async move { (turn, session.wait(turn).await) }));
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
                (turn, res) = async {
                    match &mut recover {
                        Some(wait) => wait.await,
                        None => pending().await,
                    }
                } => {
                    recover = None;
                    if res.is_ok() {
                        app.settle(turn);
                    }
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
            let records = history.page(app.transcript.rev(), 256)?;
            if records.is_empty() {
                break;
            }
            for rec in &records {
                app.committed(rec);
            }
        }
        Ok(())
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
