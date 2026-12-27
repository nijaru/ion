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
        Intent::Steer(turn) => submit(
            action,
            cancel,
            session.steer(turn, None, msg).map_ok(|_| None),
        )
        .boxed_local(),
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
        Action::Shell(_)
        | Action::Interact { .. }
        | Action::SteerAgent { .. }
        | Action::StopAgent(_)
            if cancel.is_cancelled() =>
        {
            Err(RuntimeError::AdmissionCancelled)
        }
        Action::SteerAgent { run, .. } | Action::StopAgent(run) => match session.delegation(*run) {
            None => Err(RuntimeError::InvalidConfig(
                "Agent is no longer active".into(),
            )),
            Some(agent) if agent.stopping() => Err(RuntimeError::InvalidConfig(
                "Agent is already stopping".into(),
            )),
            Some(agent) => {
                if let Action::SteerAgent { text, .. } = &action {
                    agent.steer(text.clone()).await.map(|()| None)
                } else {
                    agent.request_stop();
                    Ok(None)
                }
            }
        },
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
    if !app.pending.starting()
        && (app.pending.len() != 0 || app.pending.skill.dependent(app.composer.rev()))
    {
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
    res: Result<Option<Run>, RuntimeError>,
) -> Result<Option<Run>, TuiError> {
    app.scheduler.immediate();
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
        app.menu = None;
    }
    if res.is_ok() {
        match &action {
            Action::Submit { text, .. } => {
                if let Some(invocation) = app.pending.invocation.take() {
                    app.remember_input(invocation, false);
                } else {
                    app.remember_input(text.clone(), true);
                }
            }
            Action::Shell(text) => app.remember_input(text.clone(), false),
            Action::SendImage => {
                app.status = None;
                app.attachment = None;
                let text = app.composer.take();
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
        ) if intent == Intent::FollowUp || app.compacting => {
            app.retry_prompt(text);
            return Ok(None);
        }
        other => other,
    };
    // Only a new admission owns a task wait. A steer acknowledges an existing turn.
    if let Ok(Some(run)) = res {
        if action == Action::Resume {
            app.passive = false;
        }
        app.admitted(run.turn());
        return Ok(Some(run));
    }
    if action.admits() {
        app.admission_failed();
    }
    match (action, res) {
        (Action::SteerAgent { .. }, result) => {
            app.status = Some(match result {
                Ok(_) => "Agent accepted correction".into(),
                Err(err) => format!("Agent correction not confirmed: {err}"),
            });
        }
        (Action::StopAgent(_), result) => {
            app.status = Some(match result {
                Ok(_) => "Agent stop requested".into(),
                Err(err) => err.to_string(),
            });
        }
        (Action::Resume, Err(RuntimeError::RecoveryCancelled)) => {
            app.status = Some(TuiApp::RECOVERY_CANCELLED.into());
        }
        (Action::Resume, Ok(None)) => {
            app.status = Some("No paused turn to recover".into());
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
            app.status = Some(format!("Resume refused: {err}"));
        }
        (Action::Interrupt, res @ (Ok(None) | Err(RuntimeError::Tool(ToolError::Cleanup(_))))) => {
            // The actor has joined the task, but its settlement notice can still be queued.
            if let Some(turn) = app.active {
                app.settle(turn);
            }
            app.stop = Stop::Idle;
            let restored = app.restore_queue_suffix();
            if let Err(err) = res {
                app.status = Some(format!("Stopped{restored} · {err}"));
            } else if !restored.is_empty() {
                app.status = Some(format!("Stopped{restored}"));
            }
        }
        (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
            app.stop = Stop::Idle;
            app.passive = true;
        }
        (
            Action::Interact { .. },
            Err(err @ (RuntimeError::Tool(_) | RuntimeError::AdmissionCancelled)),
        ) => {
            app.status = Some(format!("Command control refused: {err}"));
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
            app.passive = true;
            app.restore(text, "Type /recover to recover the paused turn");
        }
        (
            Action::Submit { text, .. },
            Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting),
        ) => {
            app.restore(text, "A turn is already active");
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
            app.retry_prompt(text);
        }
        (
            Action::Submit {
                intent: Intent::Steer(_),
                text,
            },
            Err(RuntimeError::Machine(MachineError::TurnStopping(_))),
        ) => {
            app.restore(text, "Target turn is stopping");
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
            Action::Interact { .. } => app.status = Some(format!("Command control refused: {err}")),
            _ => return Err(err.into()),
        },
        (_, Err(err)) => return Err(err.into()),
        (_, Ok(_)) => {}
    }
    Ok(None)
}
