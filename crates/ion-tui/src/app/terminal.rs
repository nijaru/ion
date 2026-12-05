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

    use ion_core::{JournalError, MachineError, RecoveryProof, TurnId};
    use ion_runtime::{Notice, RuntimeError, Session, ToolError};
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
            if command.is_none()
                && let Some(action) = app.next_action()
            {
                if action == Action::Exit {
                    return Ok(());
                }
                app.stopping |= action == Action::Interrupt;
                app.scheduler.immediate();
                command = Some(Box::pin(execute(session, action)));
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
                        open_status(session, &mut app).await?;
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
                    if matches!((&action, &res), (Action::Submit { .. }, Err(RuntimeError::Machine(MachineError::TurnActive(_))))) {
                        // Compaction can acquire the runtime between settlement and admission.
                        open_status(session, &mut app).await?;
                    }
                    completed(&mut app, action, res)?;
                }
                _ = tick.tick() => {}
            }
        }
    }

    async fn open_status(session: &Session, app: &mut TuiApp) -> Result<(), RuntimeError> {
        let st = session.status_detail().await?;
        app.passive = st.passive;
        app.set_compacting(st.compacting);
        if let Some(turn) = st.active_turn {
            app.activate(turn);
        } else if let Some(turn) = app.active {
            app.settle(turn);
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
                    Err(RuntimeError::Tool(ToolError::Cleanup(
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
                if let Some(turn) = turn {
                    app.passive = false;
                    app.stopping = false;
                    app.admitted(turn);
                } else {
                    app.status = Some("No paused turn to recover".into());
                }
            }
            (Action::Resume, Err(RuntimeError::Machine(MachineError::AuthorityMismatch))) => {
                app.status = Some(
                    "Resume refused: authority mismatch. Reopen with the original profile.".into(),
                );
            }
            (
                Action::Resume,
                Err(
                    err @ (RuntimeError::Machine(_)
                    | RuntimeError::PassiveTurn(_)
                    | RuntimeError::InvalidConfig(_)
                    | RuntimeError::Journal(JournalError::Busy(_) | JournalError::LeaseHeld)),
                ),
            ) => {
                app.status = Some(format!("Resume refused: {err}"));
            }
            (_, Ok(Some(turn))) => app.admitted(turn),
            (
                Action::Interrupt,
                res @ (Ok(None) | Err(RuntimeError::Tool(ToolError::Cleanup(_)))),
            ) => {
                app.stopping = false;
                let status = app.restore_queue();
                app.status = Some(match res {
                    Err(err) => format!("{status} · {err}"),
                    Ok(_) => status.into(),
                });
            }
            (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
                app.stopping = false;
                app.passive = true;
            }
            (Action::Submit { text, .. }, Err(RuntimeError::PassiveTurn(turn))) => {
                app.activate(turn);
                app.passive = true;
                app.restore(text, "Type /resume to recover the paused turn");
            }
            (
                Action::Submit { intent, text },
                Err(RuntimeError::Machine(MachineError::TurnActive(_))),
            ) => {
                if intent == Intent::FollowUp || app.compacting {
                    app.follow_ups.push_front(text);
                } else {
                    app.restore(text, "A turn is already active");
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
                app.restore(text, "Target turn ended");
            }
            (
                Action::Submit {
                    intent: Intent::Steer(_),
                    text,
                },
                Err(RuntimeError::Machine(MachineError::InvalidEvent(s))),
            ) if s == "turn is stopping" => {
                app.restore(text, "Target turn is stopping");
            }
            (_, Err(err)) => return Err(err.into()),
            (_, Ok(None)) => {}
        }
        Ok(())
    }

    #[cfg(test)]
    #[path = "tests.rs"]
    mod tests;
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
