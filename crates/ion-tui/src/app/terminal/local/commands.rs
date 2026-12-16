use ion_core::{JournalError, MachineError, TurnId};
use ion_runtime::{CancellationToken, RuntimeError, Session, ToolError};
use ion_wire::{ContentPart, Message, Role};

use crate::{Action, Intent, TuiApp, TuiError, TuiHost, app::turns::Stop};

pub(super) async fn stop(session: &Session) -> Result<(), RuntimeError> {
    match session.interrupt().await {
        Ok(report) if report.cleanup_errors.is_empty() => Ok(()),
        Ok(report) => Err(ToolError::Cleanup(report.cleanup_errors.join("\n")).into()),
        Err(RuntimeError::PassiveTurn(_)) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) async fn open_status(session: &Session, app: &mut TuiApp) -> Result<(), RuntimeError> {
    let st = session.status_detail().await?;
    app.sync_status(&st);
    Ok(())
}

pub(super) async fn execute(
    session: &Session,
    host: &impl TuiHost,
    action: Action,
    cancel: CancellationToken,
) -> (Action, Result<Option<TurnId>, RuntimeError>) {
    let _guard = cancel.clone().drop_guard();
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
        Action::Shell(text) => {
            let call = crate::app::shell::parse(text)
                .filter(|(command, _)| !command.is_empty())
                .and_then(|(command, include)| host.shell_call(command, include));
            match call {
                Some(call) => session
                    .run_tool(call)
                    .await
                    .map(|admission| Some(admission.turn())),
                None => Err(RuntimeError::InvalidConfig(
                    "Shell commands are unavailable".into(),
                )),
            }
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
        Action::Resume => match session.recovery().await {
            Ok(Some(proof)) => session.resume(proof, cancel).await,
            Ok(None) => Ok(None),
            Err(err) => Err(err),
        },
        _ => Err(RuntimeError::InvalidConfig("invalid session action".into())),
    };
    (action, res)
}

pub(super) fn joined(
    app: &mut TuiApp,
    end: Result<ion_runtime::TurnSummary, RuntimeError>,
) -> Result<(), TuiError> {
    let warning = match end {
        Ok(end) if end.outcome == ion_core::TurnOutcome::Completed => return Ok(()),
        Ok(_) => None,
        Err(err @ RuntimeError::Tool(ToolError::Cleanup(_))) => Some(err.to_string()),
        Err(err) => return Err(err.into()),
    };
    if !app.follow_ups.is_empty() {
        app.dequeue();
    }
    if let Some(warning) = warning {
        let status = app.status.get_or_insert_with(String::new);
        if !status.contains(&warning) {
            if !status.is_empty() {
                status.push_str(" · ");
            }
            status.push_str(&warning);
        }
    }
    app.scheduler.immediate();
    Ok(())
}

pub(super) fn completed(
    app: &mut TuiApp,
    action: Action,
    res: Result<Option<TurnId>, RuntimeError>,
) -> Result<(), TuiError> {
    app.scheduler.immediate();
    if action.admits() && !matches!(res, Ok(Some(_))) {
        // A refused start has no task to join. Restore dependent follow-ups
        // here instead of dispatching them as soon as admission clears.
        if matches!(action, Action::Shell(_))
            || matches!(res, Err(RuntimeError::Wire(ion_wire::WireError::Auth(_))))
        {
            app.dequeue();
        }
        app.admission_failed();
    }
    match (action, res) {
        (Action::Resume, Err(RuntimeError::RecoveryCancelled)) => {
            app.status = Some(TuiApp::RECOVERY_CANCELLED.into());
        }
        (Action::Resume, Ok(turn)) => {
            if let Some(turn) = turn {
                app.passive = false;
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
                | RuntimeError::RecoveryInProgress
                | RuntimeError::InvalidConfig(_)
                | RuntimeError::Wire(ion_wire::WireError::Auth(_))
                | RuntimeError::Tool(ToolError::Failed(_) | ToolError::InvalidArgs(_))
                | RuntimeError::Journal(JournalError::Busy(_) | JournalError::LeaseHeld)),
            ),
        ) => {
            app.status = Some(format!("Resume refused: {err}"));
        }
        (_, Ok(Some(turn))) => app.admitted(turn),
        (Action::Interrupt, res @ (Ok(None) | Err(RuntimeError::Tool(ToolError::Cleanup(_))))) => {
            // The actor has joined the task, but its settlement notice can still be queued.
            if let Some(turn) = app.active {
                app.settle(turn);
            }
            app.stop = Stop::Idle;
            let status = app.restore_queue();
            app.status = match res {
                Err(err) => Some(format!("{status} · {err}")),
                Ok(_) if status != "Stopped" => Some(status.into()),
                Ok(_) => None,
            };
        }
        (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
            app.stop = Stop::Idle;
            app.passive = true;
        }
        (
            Action::Shell(text),
            Err(
                err @ (RuntimeError::Tool(_)
                | RuntimeError::Machine(_)
                | RuntimeError::Compacting
                | RuntimeError::PassiveTurn(_)
                | RuntimeError::InvalidConfig(_)),
            ),
        ) => {
            app.restore_shell(text, &err.to_string());
        }
        (Action::Submit { text, .. }, Err(RuntimeError::Wire(ion_wire::WireError::Auth(msg)))) => {
            app.restore(text, &msg);
        }
        (Action::Submit { text, .. }, Err(RuntimeError::PassiveTurn(turn))) => {
            app.activate(turn);
            app.passive = true;
            app.restore(text, "Type /recover to recover the paused turn");
        }
        (
            Action::Submit { intent, text },
            Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting),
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
            app.follow_ups.push_front(text);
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
