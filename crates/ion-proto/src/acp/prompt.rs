use super::output::Sender;
use ion_agent::{Notice, Observer, RuntimeError, SessionClient, ToolError};
use ion_ai::Message;
use ion_session::TurnOutcome;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Updates, wire::Fault};
use crate::ProtoError;

pub(super) async fn run(
    id: &str,
    session: &SessionClient,
    msg: Message,
    tx: &Sender,
    cancel: &CancellationToken,
) -> Result<Result<Value, Fault>, ProtoError> {
    let (obs, status) = match session.observe_with_status().await {
        Ok(status) => status,
        Err(err) => return Ok(Err(Fault::runtime(err))),
    };
    if status.passive() {
        return Ok(Err(Fault::runtime(
            "session has an interrupted turn; reopen it in Ion and use /recover, or start a new session",
        )));
    }
    let run = match session.submit_fresh(msg, cancel.clone()).await {
        Ok(run) => run,
        Err(RuntimeError::AdmissionCancelled) => return Ok(stop(TurnOutcome::Stopped)),
        Err(err) => return Ok(Err(Fault::runtime(err))),
    };
    let updates = Updates { seq: status.rev };
    let stream = stream(id, session, tx, obs, &run, updates);
    tokio::pin!(stream);
    tokio::select! {
        res = &mut stream => res,
        () = cancel.cancelled() => {
            // Output may be blocked long after settlement. Request a stop in
            // parallel, but only the run's settlement can report cancellation.
            let (res, requested) = tokio::join!(stream, run.request_stop());
            match res {
                Ok(Ok(value)) => Ok(requested.map(|_| value).map_err(Fault::runtime)),
                other => other,
            }
        }
    }
}

async fn stream(
    id: &str,
    session: &SessionClient,
    tx: &Sender,
    mut obs: Observer,
    run: &ion_agent::Run,
    mut updates: Updates,
) -> Result<Result<Value, Fault>, ProtoError> {
    let wait = run.wait();
    tokio::pin!(wait);
    let end = loop {
        tokio::select! {
            res = &mut wait => break res,
            note = obs.recv() => match note {
                // ACP v1 chunks are append-only: publish only committed output.
                Some(Notice::Committed(rec)) => updates.record(tx, id, &rec, false).await?,
                Some(Notice::Lagged { .. }) => {
                    replay(id, session, tx, &mut updates, false).await?;
                }
                None => break wait.await,
                _ => {}
            }
        }
    };
    // A cleanup failure also settles the task and can overtake committed tool results.
    if matches!(end, Ok(_) | Err(RuntimeError::Tool(ToolError::Cleanup(_)))) {
        replay(id, session, tx, &mut updates, false).await?;
    }
    Ok(end
        .map_err(Fault::runtime)
        .and_then(|end| stop(end.outcome)))
}

fn stop(outcome: TurnOutcome) -> Result<Value, Fault> {
    let reason = match outcome {
        TurnOutcome::Completed => "end_turn",
        TurnOutcome::MaxTokens => "max_tokens",
        TurnOutcome::Stopped => "cancelled",
        TurnOutcome::Failed(err) => return Err(Fault::runtime(err)),
    };
    Ok(json!({"stopReason": reason}))
}

pub(super) async fn replay(
    id: &str,
    session: &SessionClient,
    tx: &Sender,
    updates: &mut Updates,
    history: bool,
) -> Result<(), ProtoError> {
    let mut replay = session.replay(updates.seq).await?;
    while let Some(rec) = replay.next().await? {
        updates.record(tx, id, &rec, history).await?;
    }
    Ok(())
}
