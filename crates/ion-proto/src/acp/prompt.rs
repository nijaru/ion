use std::io;

use ion_core::{Entry, SqliteHistory, TurnId, TurnOutcome};
use ion_runtime::{Notice, Observer};
use ion_wire::Message;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Bound, Updates, wire::Fault};
use crate::{ProtoError, blocking};

pub(super) async fn run(
    bound: &Bound,
    msg: Message,
    tx: &mpsc::Sender<Vec<u8>>,
    cancel: &CancellationToken,
) -> Result<Result<Value, Fault>, ProtoError> {
    let (seq, _) = match bound.session.status().await {
        Ok(status) => status,
        Err(err) => return Ok(Err(Fault::runtime(err))),
    };
    let obs = bound.session.observe();
    let turn = match bound.session.submit(msg).await {
        Ok(adm) => adm.turn(),
        Err(err) => return Ok(Err(Fault::runtime(err))),
    };
    let mut updates = Updates::default();
    updates.seq = seq;
    let stream = stream(bound, tx, obs, turn, updates);
    tokio::pin!(stream);
    tokio::select! {
        res = &mut stream => res,
        () = cancel.cancelled() => {
            // Keep stdout ordered while the runtime joins cancellation, even if a send is blocked.
            let (res, _) = tokio::join!(stream, bound.session.interrupt());
            res
        }
    }
}

async fn stream(
    bound: &Bound,
    tx: &mpsc::Sender<Vec<u8>>,
    mut obs: Observer,
    turn: TurnId,
    mut updates: Updates,
) -> Result<Result<Value, Fault>, ProtoError> {
    let mut live = true;
    loop {
        match obs.recv().await {
            Some(Notice::Live(tail)) if live => updates.live(tx, &bound.id, tail).await?,
            Some(Notice::Committed(rec)) => updates.record(tx, &bound.id, &rec, false).await?,
            Some(Notice::TurnSettled { turn: ended, .. }) if ended == turn => break,
            Some(Notice::Lagged { .. }) => {
                // Snapshots already rendered by replay cannot be attributed to a specific attempt.
                live = false;
                if replay(bound, tx, &mut updates, false).await? == Some(turn) {
                    break;
                }
            }
            None => break,
            _ => {}
        }
    }
    Ok(bound
        .session
        .wait(turn)
        .await
        .map_err(Fault::runtime)
        .and_then(|out| stop(out.outcome)))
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
    tx: &mpsc::Sender<Vec<u8>>,
    updates: &mut Updates,
    history: bool,
) -> Result<Option<TurnId>, ProtoError> {
    let path = bound
        .session
        .history_path()
        .ok_or_else(|| io::Error::other("ACP replay requires a saved session"))?
        .to_owned();
    let (mut db, through) = blocking(move || {
        let db = SqliteHistory::open(path)?;
        let rev = db.rev()?;
        Ok((db, rev))
    })
    .await?;
    let mut ended = None;
    while updates.seq < through {
        let after = updates.seq;
        let (next, records) = blocking(move || {
            let records = db.page(after, 8)?;
            Ok((db, records))
        })
        .await?;
        db = next;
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
