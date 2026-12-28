use futures_util::{FutureExt, TryFutureExt, future::LocalBoxFuture};
use ion_agent::{CancellationToken, Run, RuntimeError, SessionClient, ToolError};
use ion_ai::{ContentPart, Message, Role};
use ion_session::{JournalError, MachineError};

use crate::{Action, Intent, TuiApp, TuiError, TuiHost, app::turns::Stop};

pub(super) async fn resolve(
    session: &SessionClient,
    app: &mut TuiApp,
    action: Action,
    res: Result<Option<Run>, RuntimeError>,
) -> Result<Option<Run>, TuiError> {
    // Compaction can acquire the runtime between settlement and admission.
    if matches!(
        (&action, &res),
        (
            Action::Submit { .. },
            Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting)
        )
    ) {
        app.sync_status(&session.status_detail().await?);
    }
    completed(app, action, res)
}

pub(super) fn execute<'a>(
    session: &'a SessionClient,
    host: &'a impl TuiHost,
    action: Action,
    cancel: CancellationToken,
) -> LocalBoxFuture<'a, (Action, Result<Option<Run>, RuntimeError>)> {
    let Action::Submit { intent, text } = &action else {
        return execute_control(session, host, action, cancel).boxed_local();
    };
    let msg = Message {
        role: Role::User,
        parts: vec![ContentPart::Text(text.clone())],
    };
    match *intent {
        Intent::Start => submit(action, cancel, session.submit(msg).map_ok(Some)).boxed_local(),
        // Capture the queue generation at dispatch, before the first poll.
        Intent::FollowUp => {
            submit(action, cancel, session.follow_up(msg).map_ok(Some)).boxed_local()
        }
    }
}

async fn submit(
    action: Action,
    cancel: CancellationToken,
    admission: impl Future<Output = Result<Option<Run>, RuntimeError>>,
) -> (Action, Result<Option<Run>, RuntimeError>) {
    // Esc can win the input select before the first poll. Once handoff
    // begins, wait for the receipt even if cancellation races the commit.
    let result = if cancel.is_cancelled() {
        Err(RuntimeError::AdmissionCancelled)
    } else {
        admission.await
    };
    (action, result)
}

async fn execute_control(
    session: &SessionClient,
    host: &impl TuiHost,
    action: Action,
    cancel: CancellationToken,
) -> (Action, Result<Option<Run>, RuntimeError>) {
    let _guard = cancel.clone().drop_guard();
    let res = match &action {
        Action::Shell(_) | Action::Interact { .. } if cancel.is_cancelled() => {
            Err(RuntimeError::AdmissionCancelled)
        }
        // Reject stale controls before recording user input. The tool
        // repeats this lookup and claims the sole collector after commit.
        Action::Interact { id, input }
            if !session.commands().iter().any(|job| {
                job.id == *id
                    && job.state
                        == if input.is_some() {
                            ion_agent::CommandState::Running
                        } else {
                            ion_agent::CommandState::Finished
                        }
            }) =>
        {
            Err(RuntimeError::InvalidConfig(
                "Command is no longer available for that action".into(),
            ))
        }
        Action::Interact { id, input } => match host.job_call(*id, input.as_deref()) {
            Some(call) => session.run_tool(call).await.map(Some),
            None => Err(RuntimeError::InvalidConfig(
                "Command controls are unavailable".into(),
            )),
        },
        Action::Shell(text) => {
            let call = crate::app::shell::parse(text)
                .filter(|(command, _)| !command.is_empty())
                .and_then(|(command, include)| host.shell_call(command, include));
            match call {
                Some(call) => session.run_tool(call).await.map(Some),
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
    end: Result<ion_agent::TurnSummary, RuntimeError>,
) -> Result<(), TuiError> {
    let warning = match end {
        Ok(end) if end.outcome == ion_session::TurnOutcome::Completed => return Ok(()),
        Ok(_) => None,
        Err(err @ RuntimeError::Tool(ToolError::Cleanup(_))) => Some(err.to_string()),
        Err(err) => return Err(err.into()),
    };
    // A stop acknowledgement can release the editor before this task joins.
    // A newly queued start owns its own steers and follow-ups.
    if !app.session.pending.starting()
        && (app.session.pending.len() != 0
            || app.session.pending.skill.dependent(app.ui.composer.rev()))
    {
        app.dequeue();
    }
    if let Some(warning) = warning {
        let status = app.session.warning.get_or_insert_with(String::new);
        if !status.contains(&warning) {
            if !status.is_empty() {
                status.push_str(" · ");
            }
            status.push_str(&warning);
        }
    }
    app.session.scheduler.immediate();
    Ok(())
}

pub(super) fn completed(
    app: &mut TuiApp,
    action: Action,
    res: Result<Option<Run>, RuntimeError>,
) -> Result<Option<Run>, TuiError> {
    app.session.scheduler.immediate();
    // Retain control input only on a definite refusal, never an uncertain receipt.
    if action.sends_line()
        && !matches!(
            &res,
            Err(RuntimeError::InvalidConfig(_)
                | RuntimeError::AdmissionCancelled
                | RuntimeError::Journal(JournalError::Busy(_))
                | RuntimeError::Machine(_)
                | RuntimeError::Compacting
                | RuntimeError::PassiveTurn(_))
        )
    {
        app.session.menu = None;
    }
    if res.is_ok() {
        match &action {
            Action::Submit { text, .. } => {
                if let Some(invocation) = app.session.pending.invocation.take() {
                    app.remember_input(invocation, false);
                } else {
                    app.remember_input(text.clone(), true);
                }
            }
            Action::Shell(text) => app.remember_input(text.clone(), false),
            Action::SendImage => {
                app.ui.status = None;
                app.session.attachment = None;
                let text = app.ui.composer.take();
                app.remember_input(text, true);
            }
            _ => {}
        }
    }
    // Only a transient scheduling conflict may retain dependent input.
    let (action, res) = match (action, res) {
        (
            Action::Submit { intent, text },
            Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting),
        ) if intent == Intent::FollowUp || app.session.compacting => {
            app.retry_prompt(text);
            return Ok(None);
        }
        other => other,
    };
    if let Ok(Some(run)) = res {
        if action == Action::Resume {
            app.session.passive = false;
        }
        app.admitted(run.turn());
        return Ok(Some(run));
    }
    if action.admits() {
        app.admission_failed();
    }
    match (action, res) {
        (Action::Resume, Err(RuntimeError::RecoveryCancelled)) => {
            app.ui.status = Some(TuiApp::RECOVERY_CANCELLED.into());
        }
        (Action::Resume, Ok(None)) => {
            app.ui.status = Some("No paused turn to recover".into());
        }
        (
            Action::Resume,
            Err(
                err @ (RuntimeError::Machine(_)
                | RuntimeError::PassiveTurn(_)
                | RuntimeError::RecoveryInProgress
                | RuntimeError::InvalidConfig(_)
                | RuntimeError::Wire(ion_ai::WireError::Auth(_))
                | RuntimeError::Tool(ToolError::Failed(_) | ToolError::InvalidArgs(_))
                | RuntimeError::Journal(JournalError::Busy(_) | JournalError::LeaseHeld)),
            ),
        ) => {
            app.session.warning = Some(format!("Resume refused: {err}"));
        }
        (Action::Interrupt, res @ (Ok(None) | Err(RuntimeError::Tool(ToolError::Cleanup(_))))) => {
            // The actor has joined the task, but its settlement notice can still be queued.
            if let Some(turn) = app.session.active {
                app.settle(turn);
            }
            app.session.stop = Stop::Idle;
            let restored = app.restore_queue_suffix();
            if let Err(err) = res {
                app.session.warning = Some(format!("Stopped{restored} · {err}"));
            } else if !restored.is_empty() {
                app.ui.status = Some(format!("Stopped{restored}"));
            }
        }
        (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
            app.session.stop = Stop::Idle;
            app.session.passive = true;
        }
        (
            Action::Interact { .. },
            Err(err @ (RuntimeError::Tool(_) | RuntimeError::AdmissionCancelled)),
        ) => {
            app.ui.status = Some(format!("Command control refused: {err}"));
        }
        (Action::Shell(text), Err(RuntimeError::AdmissionCancelled)) => {
            app.restore_shell(text, "Shell command not run");
        }
        (Action::Shell(text), Err(err @ RuntimeError::Tool(_))) => {
            app.restore_shell(text, &err.to_string());
        }
        (Action::SendImage, Err(err @ RuntimeError::Wire(_))) => app.image_refused(err),
        (Action::Submit { text, .. }, Err(RuntimeError::Wire(ion_ai::WireError::Auth(msg)))) => {
            app.restore(text, &msg);
        }
        (Action::Submit { text, .. }, Err(RuntimeError::AdmissionCancelled)) => {
            app.restore(text, "Prompt cancelled");
        }
        (Action::Submit { text, .. }, Err(RuntimeError::PassiveTurn(turn))) => {
            app.activate(turn);
            app.session.passive = true;
            app.restore(text, "Type /recover to recover the paused turn");
        }
        (
            Action::Submit { text, .. },
            Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting),
        ) => {
            app.restore(text, "A turn is already active");
        }
        // Only definite refusals return input to the editor. In particular,
        // a lost commit acknowledgement must never offer a command again.
        (
            action,
            Err(
                err @ (RuntimeError::Journal(JournalError::Busy(_))
                | RuntimeError::Machine(_)
                | RuntimeError::Compacting
                | RuntimeError::PassiveTurn(_)
                | RuntimeError::InvalidConfig(_)),
            ),
        ) => match action {
            Action::Submit { text, .. } => app.restore(text, &err.to_string()),
            Action::Shell(text) => app.restore_shell(text, &err.to_string()),
            Action::SendImage => app.image_refused(err),
            Action::Interact { .. } => {
                app.ui.status = Some(format!("Command control refused: {err}"))
            }
            _ => return Err(err.into()),
        },
        (_, Err(err)) => return Err(err.into()),
        (_, Ok(_)) => {}
    }
    Ok(None)
}
