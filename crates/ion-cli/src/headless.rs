//! Foreground publication of shared Host control, not another execution owner.
use std::io;

use anyhow::{Result, anyhow};
use ion_ai::Message;
use ion_app::{
    ControlUpdate, Observation, OperationOutcome, ReturnReason, ReturnedInput, SessionControl,
    SessionSetup, UnresolvedInput, UserInput,
};
use ion_core::{AgentError, AgentEvent};
use serde_json::json;
use tokio::io::Interest;

use crate::{agent_events, publication::Output, stdio::Stdio};

mod outcomes;
use outcomes::Outcomes;

pub(super) enum Request {
    Prompts(Vec<Message>),
    Compact(Option<String>),
}

pub(super) async fn run(
    setup: SessionSetup,
    request: Request,
    json_output: bool,
    mut signal: tokio::signal::unix::Signal,
    termination: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let mut control = setup.into_application_control::<usize>();
    let mut outcomes = Outcomes::default();
    let launch = async {
        // Capture both streams before changing flags: `2>&1` can alias them.
        let (stdout, stderr) = Stdio::open(
            (io::stdout(), Interest::WRITABLE),
            (io::stderr(), Interest::WRITABLE),
        )?;
        let mut stdout = Output::new(stdout);
        let mut stderr = Output::new(stderr);
        if json_output {
            stdout.enqueue(
                json!({"type":"session","id":control.session_id(),"cwd":control.session().cwd(),"persisted":control.session().is_persisted()}),
            )?;
        } else {
            stderr.enqueue(format!("[session: {}]", control.session_id()))?;
        }
        // A signal received during binding must not admit the launch batch.
        tokio::select! {
            biased;
            _ = crate::termination::requested(&mut signal, &termination) => return Err(AgentError::Cancelled.into()),
            () = std::future::ready(()) => {}
        }
        match request {
            Request::Prompts(messages) => {
                let inputs = control
                    .submit_batch(
                        messages
                            .into_iter()
                            .enumerate()
                            .map(|(index, message)| (UserInput::Message(message), index))
                            .collect(),
                    )
                    .map_err(|rejected| rejected.reason)?;
                outcomes = Outcomes::new(inputs.len());
            }
            Request::Compact(instructions) => {
                control
                    .compact(instructions, 0)
                    .map_err(|(_, error)| error)?;
            }
        }
        Ok((stdout, stderr))
    }
    .await;
    let (mut stdout, mut stderr) = match launch {
        Ok(streams) => streams,
        Err(error) => return close(control, Err(error), &mut outcomes).await.0,
    };
    let output = if json_output {
        &mut stdout
    } else {
        &mut stderr
    };
    let mut listening = true;
    let mut publication_error = None;
    let mut rejected = None;
    let mut omitted = 0u64;
    // Once this publisher loses a prefix, suppress the remaining provisional
    // stream. The reliable committed final below is the reconciliation boundary.
    let mut suppress_progress = false;
    let background = control.background();
    let mut background_revision = 0;
    let mut completion_revision = 0;
    let mut poll_control = true;
    let mut parent_result = None;
    let result = loop {
        let readiness = control.completion_changes();
        if parent_result.is_some()
            && !poll_control
            && !control.is_busy()
            && !readiness.has_pending_wake()
            && !background.as_ref().is_some_and(|owner| owner.has_work())
        {
            let result = parent_result.take().expect("settled parent");
            break match &background {
                Some(owner) => match (result, owner.check()) {
                    (result, Ok(())) => result,
                    (Ok(_), Err(error)) => Err(error.into()),
                    (Err(parent), Err(error)) => Err(anyhow::Error::new(error)
                        .context(format!("parent settlement also failed: {parent:#}"))),
                },
                None => result,
            };
        }
        tokio::select! {
            _ = readiness.changed(completion_revision) => {
                completion_revision = readiness.revision();
                poll_control = true;
            }
            _ = crate::termination::requested(&mut signal, &termination), if listening => {
                listening = false;
                control.request_shutdown();
                if parent_result.is_some() { parent_result = Some(Err(AgentError::Cancelled.into())); }
            }
            published = output.advance(), if output.is_healthy() && output.has_pending() => {
                if let Err(error) = published {
                    publication_error = Some(error);
                    control.request_shutdown();
                }
            }
            revision = async { background.as_ref().expect("guarded owner").changed(background_revision).await }, if background.is_some() => {
                background_revision = revision;
                let owner = background.as_ref().expect("guarded owner");
                if owner.check().is_err() { control.request_shutdown(); }
                // Invalidation only: actual results remain in bounded owner
                // custody and committed facts, independent of this publisher.
                if output.can_acquire() {
                    let record = if json_output { output.enqueue(json!({"type":"background_changed","revision":revision,"resync":"inspect"})) }
                        else { output.enqueue("[background task state changed; results remain inspectable]".to_owned()) };
                    if let Err(error) = record { publication_error = Some(error); control.request_shutdown(); }
                }
            }
            update = control.next(), if poll_control => match outcomes.observe(update) {
                ControlUpdate::BindingFinished(_) | ControlUpdate::RequestAdmission(_) | ControlUpdate::RecoveryAdmission(_) => {
                    // This client launches only anonymous prompts or compaction.
                    // Do not silently consume an unrequested management result.
                    control.request_shutdown();
                    parent_result = Some(Err(anyhow!("unexpected application admission result in headless mode")));
                }
                ControlUpdate::McpReconnectFinished(finished) => {
                    let record = match finished.result {
                        Ok(report) => json!({"type":"mcp_reconnect_finished","server":finished.server,"success":true,"diagnostics":report.diagnostics}),
                        Err(error) => json!({"type":"mcp_reconnect_finished","server":finished.server,"success":false,"error":format!("{error:#}")}),
                    };
                    let queued = if json_output { output.enqueue(record) } else { output.enqueue(record.to_string()) };
                    if let Err(error) = queued {
                        publication_error = Some(error);
                        control.request_shutdown();
                    }
                }
                ControlUpdate::Automated { .. } => {}
                ControlUpdate::Activity(Observation::Event { event, .. }) => {
                    // Final is delivered reliably from settlement, never twice
                    // and never dependent on a provisional observation ring.
                    if matches!(event.as_ref(), AgentEvent::Final(_)) { continue; }
                    if suppress_progress || !output.can_acquire() {
                        omitted = omitted.saturating_add(1);
                        suppress_progress = true;
                        continue;
                    }
                    let queued = if json_output {
                        output.enqueue(agent_events::event_record(&event))
                    } else if let Some(text) = agent_events::diagnostic(&event) {
                        output.enqueue(text)
                    } else { Ok(()) };
                    if let Err(error) = queued {
                        publication_error = Some(error);
                        control.request_shutdown();
                    }
                }
                ControlUpdate::Activity(Observation::ShellOutput { .. }) => {},
                ControlUpdate::Activity(Observation::Gap { skipped }) => {
                    omitted = omitted.saturating_add(skipped);
                    suppress_progress = true;
                }
                ControlUpdate::Returned(input) => {
                    let stopped = matches!(input.reason, ReturnReason::Stopped);
                    let error = returned_error(input);
                    rejected = Some(match rejected.take() {
                        None => error,
                        Some(primary) if stopped => primary,
                        Some(primary) => primary.context(format!("another input also failed: {error:#}")),
                    });
                }
                ControlUpdate::Unresolved(input) => {
                    rejected = Some(unresolved_error(input));
                    control.request_shutdown();
                }
                ControlUpdate::Settled(settlement) => {
                    let result = answer(settlement.outcome);
                    if result.is_err() { control.request_shutdown(); }
                    // Failed/cancelled work cannot be hidden by a later result.
                    if parent_result.as_ref().is_none_or(Result::is_ok) { parent_result = Some(result); }
                }
                ControlUpdate::Idle => {
                    poll_control = false;
                    if let Some(error) = rejected.take() {
                        control.request_shutdown();
                        parent_result = Some(match parent_result.take() {
                            Some(Err(primary)) => Err(primary.context(format!("input also returned: {error:#}"))),
                            _ => Err(error),
                        });
                    }
                    if parent_result.is_none() {
                        control.request_shutdown();
                        parent_result = Some(Err(anyhow!("operation ended without settlement")));
                    }
                }
                ControlUpdate::Input { .. }
                | ControlUpdate::Dispatched { .. }
                | ControlUpdate::Accepted { .. }
                | ControlUpdate::QuestionChanged => {}
            }
        }
    };

    // Final publication may block indefinitely on an otherwise healthy pipe.
    // None of that wait should retain the Session writer.
    let (mut result, cleanup_failed) = close(control, result, &mut outcomes).await;
    let unresolved = outcomes.unresolved();
    if unresolved && result.is_ok() {
        result = Err(anyhow!(
            "prompt disposition is unresolved; inspect the Session before retrying"
        ));
    }
    let mut publication = output.finish().await;
    if publication.is_ok() && output.is_healthy() {
        if suppress_progress {
            let notice = if json_output {
                output
                    .enqueue(json!({"type":"observation_gap","skipped":omitted,"resync":"inspect"}))
            } else {
                output.enqueue(
                    "[progress omitted; committed Session history remains inspectable]".to_owned(),
                )
            };
            publication = combine(publication, notice, "gap notice also failed");
            publication = combine(
                publication,
                output.finish().await,
                "gap publication also failed",
            );
        }
        if json_output && publication.is_ok() {
            if let Ok(text) = &result {
                publication = output.enqueue(json!({"type":"final","text":text}));
                publication = combine(
                    publication,
                    output.finish().await,
                    "final publication also failed",
                );
            }
            if publication.is_ok() {
                let status = match &result {
                    _ if unresolved => "unresolved",
                    _ if cleanup_failed => "failed",
                    Ok(_) => "completed",
                    Err(error)
                        if matches!(
                            error.downcast_ref::<AgentError>(),
                            Some(AgentError::Cancelled)
                        ) =>
                    {
                        "cancelled"
                    }
                    Err(_) => "failed",
                };
                let mut end = json!({"type":"run_end","status":status,"inputs":outcomes});
                if cleanup_failed {
                    end["cleanup_failed"] = json!(true);
                }
                if let Err(error) = &result {
                    end["error"] = json!(format!("{error:#}"));
                }
                publication = output.enqueue(end);
                publication = combine(
                    publication,
                    output.finish().await,
                    "terminal publication also failed",
                );
            }
        }
    }
    if let Some(error) = publication_error {
        publication = combine(Err(error), publication, "output settlement also failed");
    }
    let text = combine(result, publication, "publication also failed")?;
    if !json_output {
        stdout.enqueue(text)?;
        stdout.finish().await?;
    }
    Ok(())
}

async fn close<T>(
    control: SessionControl<usize>,
    mut result: Result<T>,
    outcomes: &mut Outcomes,
) -> (Result<T>, bool) {
    let report = match control.begin_close().join().await {
        Ok(report) => report,
        Err(error) => return (combine(result, Err(error), "cleanup also failed"), true),
    };
    let cleanup_failed = !report.cleanup_errors.is_empty();
    for error in report.cleanup_errors {
        result = combine(result, Err(error.into()), "cleanup also failed");
    }
    for update in report.updates {
        let (new, context) = match outcomes.observe(update) {
            ControlUpdate::Settled(settlement) => (
                answer(settlement.outcome).map(|_| ()),
                "settlement also failed",
            ),
            ControlUpdate::Returned(input) => (Err(returned_error(input)), "input also returned"),
            ControlUpdate::Unresolved(input) => {
                (Err(unresolved_error(input)), "input also unresolved")
            }
            _ => continue,
        };
        result = combine(result, new, context);
    }
    (result, cleanup_failed)
}

fn returned_error(input: ReturnedInput<usize>) -> anyhow::Error {
    let error = match input.reason {
        ReturnReason::Preparation(error) => error,
        ReturnReason::Stopped => AgentError::Cancelled.into(),
        ReturnReason::PredecessorFailed => {
            anyhow!("input was not attempted because preceding work failed")
        }
        reason => anyhow!(
            "input was not accepted: {}",
            agent_events::return_reason(&reason)
        ),
    };
    match input.preparation_error {
        Some(preparation) => error.context(format!("preparation also failed: {preparation:#}")),
        None => error,
    }
}

fn unresolved_error(input: UnresolvedInput<usize>) -> anyhow::Error {
    anyhow!(
        "input commit is unresolved in Session {}; inspect it before retrying",
        input.session
    )
}

fn answer(outcome: OperationOutcome) -> Result<String> {
    match outcome {
        OperationOutcome::NotDispatched(error) => Err(error),
        OperationOutcome::Turn(result) => result.map_err(Into::into),
        OperationOutcome::Compact(result) => result
            .map(|changed| {
                if changed {
                    "Context summarized; raw Session history retained"
                } else {
                    "No settled history to summarize"
                }
                .to_owned()
            })
            .map_err(Into::into),
        OperationOutcome::Shell(_) => unreachable!("headless request never dispatches shell"),
    }
}

fn combine<T>(first: Result<T>, second: Result<()>, context: &str) -> Result<T> {
    match (first, second) {
        (Err(error), Err(second)) => Err(error.context(format!("{context}: {second:#}"))),
        (Err(error), _) => Err(error),
        (Ok(value), Ok(_)) => Ok(value),
        (Ok(_), Err(error)) => Err(error),
    }
}
