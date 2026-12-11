use super::output::Sender;
use ion_core::{Entry, TurnId, TurnOutcome};
use ion_runtime::{Notice, Observer};
use ion_wire::Message;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Bound, Updates, wire::Fault};
use crate::ProtoError;

pub(super) async fn run(
    bound: &Bound,
    msg: Message,
    tx: &Sender,
    cancel: &CancellationToken,
) -> Result<Result<Value, Fault>, ProtoError> {
    let status = match bound.opened.session.status_detail().await {
        Ok(status) => status,
        Err(err) => return Ok(Err(Fault::runtime(err))),
    };
    if status.passive {
        return Ok(Err(Fault::runtime(
            "session has an interrupted turn; reopen it in Ion and use /recover, or start a new session",
        )));
    }
    if cancel.is_cancelled() {
        return Ok(stop(TurnOutcome::Stopped));
    }
    let obs = bound.opened.session.observe();
    let turn = match bound.opened.session.submit(msg).await {
        Ok(adm) => adm.turn(),
        Err(err) => return Ok(Err(Fault::runtime(err))),
    };
    let updates = Updates { seq: status.rev };
    let stream = stream(bound, tx, obs, turn, updates);
    tokio::pin!(stream);
    tokio::select! {
        res = &mut stream => res,
        () = cancel.cancelled() => {
            // Keep stdout ordered while the runtime joins cancellation, even if a send is blocked.
            let (res, stopped) = tokio::join!(stream, bound.opened.session.interrupt());
            match stopped.map_err(Fault::runtime).and_then(|report| {
                crate::settled(report.cleanup_errors).map_err(Fault::runtime)
            }) {
                Ok(()) => match res {
                    Ok(Ok(_)) => Ok(stop(TurnOutcome::Stopped)),
                    other => other,
                },
                Err(err) => Ok(Err(err)),
            }
        }
    }
}

async fn stream(
    bound: &Bound,
    tx: &Sender,
    mut obs: Observer,
    mut turn: TurnId,
    mut updates: Updates,
) -> Result<Result<Value, Fault>, ProtoError> {
    let session = &bound.opened.session;
    loop {
        let wait = session.wait(turn);
        tokio::pin!(wait);
        let end = loop {
            tokio::select! {
                res = &mut wait => break res,
                note = obs.recv() => match note {
                    // ACP v1 chunks are append-only: publish only committed output.
                    Some(Notice::Committed(rec)) => updates.record(tx, &bound.id, &rec, false).await?,
                    Some(Notice::Lagged { .. }) => {
                        replay(bound, tx, &mut updates, false).await?;
                    }
                    None => break wait.await,
                    _ => {}
                }
            }
        };
        let end = match end {
            Ok(end) => end,
            Err(err) => return Ok(Err(Fault::runtime(err))),
        };
        // Settlement can win the race with the last committed update.
        replay(bound, tx, &mut updates, false).await?;
        match session.next_continuation(&end).await {
            Ok(Some(next)) => turn = next,
            Ok(None) => return Ok(stop(end.outcome)),
            Err(err) => return Ok(Err(Fault::runtime(err))),
        }
    }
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
    bound: &Bound,
    tx: &Sender,
    updates: &mut Updates,
    history: bool,
) -> Result<Option<TurnId>, ProtoError> {
    let through = bound.opened.session.status().await?.0;
    let mut ended = None;
    while updates.seq < through {
        let records = bound.opened.session.page(updates.seq, 8).await?;
        if records.is_empty() {
            return Err(ProtoError::HistoryGap(updates.seq.0.saturating_add(1)));
        }
        for rec in records.iter().take_while(|rec| rec.seq <= through) {
            if let Entry::TurnEnded { turn, .. } = rec.entry {
                ended = Some(turn);
            }
            updates.record(tx, &bound.id, rec, history).await?;
        }
    }
    Ok(ended)
}
