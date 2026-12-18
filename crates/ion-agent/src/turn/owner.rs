//! Decisions at the journal boundary. No executor, writer or resource handles.
use super::{
    Admission, Batch, Requests, Room, VIEW_LIMIT,
    lifecycle::{Change, Lifecycle},
};
use ion_session::{
    Authority, Committed, Effect, Event, ExecutionId, JournalHead, KeyReceipt, MachineError,
    Record, Step, TurnId, TurnMachine, WallMs,
};

/// A keyed retry answers from the journal even after cancellation or loss of
/// provider access. Only new input needs host capacity and authorization.
pub fn admit<E: From<MachineError>>(
    head: &JournalHead,
    receipt: Option<&KeyReceipt>,
    event: Event,
    check_fresh: impl FnOnce(&Event) -> Result<(), E>,
) -> Result<(TurnId, Step), E> {
    if receipt.is_none() {
        check_fresh(&event)?;
    }
    let step = TurnMachine::step(head, receipt, event)?;
    let turn = step
        .receipt()
        .ok_or_else(|| MachineError::InvalidEvent("missing admission receipt".into()))?;
    Ok((turn, step))
}

/// Validate custody before preparing tools. Operator recovery only observes
/// lost work and must never acquire a new model or tool profile.
pub fn resume<E: From<MachineError>>(
    head: &JournalHead,
    target: ExecutionId,
    running: bool,
    prepare: impl FnOnce() -> Result<Authority, E>,
    now: impl FnOnce() -> WallMs,
) -> Result<Option<(TurnId, Step)>, E> {
    let Some(active) = &head.active else {
        return Ok(None);
    };
    if running {
        return Err(MachineError::TurnActive(active.turn).into());
    }
    target.check(head)?;
    let authority = if active.is_operator() {
        active
            .authority()
            .cloned()
            .ok_or(MachineError::AuthorityMismatch)?
    } else {
        prepare()?
    };
    let event = Event::Resume {
        target,
        authority,
        wall_ms: now(),
    };
    Ok(Some((active.turn, TurnMachine::step(head, None, event)?)))
}

#[derive(Default)]
pub struct Owner {
    pub requests: Requests,
    pub lifecycle: Lifecycle,
}

#[allow(async_fn_in_trait)]
pub trait Sink {
    type Error;
    fn owner(&mut self) -> &mut Owner;
    fn record(&mut self, _record: &Record, _change: Change, _continuation: Option<TurnId>) {}
    fn cancel_admitted(&mut self);
    fn cancel_active(&mut self, turn: TurnId);
    fn request(
        &mut self,
        turn: TurnId,
        attempt: ion_session::AttemptId,
        instructions: Option<String>,
    );
    fn parallel_group(&self, _tool: &str) -> Option<&'static str> {
        None
    }
    async fn estimate(&mut self) -> Result<Room, Self::Error>;
    fn batch(&mut self, batch: Batch);
    async fn compact(&mut self, instructions: Option<String>) -> Result<(), Self::Error>;
}

const CONTINUATION: &str = "Preserve the active user request, verified progress, remaining authorized work, the next concrete action, and any blockers or missing permissions for the continuation.";

fn continuation_instructions(instructions: Option<String>) -> String {
    let mut instructions = instructions.unwrap_or_default();
    if !instructions.is_empty() {
        instructions.push_str("\n\n");
    }
    instructions.push_str(CONTINUATION);
    instructions
}

/// Install all records synchronously before yielding work. A guard cancelled
/// during admission stops the newly installed turn, not its predecessor.
pub async fn install<H: Sink>(
    host: &mut H,
    committed: Committed,
    mut approved: Option<Room>,
    activate: impl FnOnce(&mut H),
    cancelled: impl FnOnce() -> bool,
) -> Result<Option<KeyReceipt>, H::Error> {
    let applied = match committed {
        Committed::Existing(receipt) => return Ok(Some(receipt)),
        Committed::Noop => return Ok(None),
        Committed::Applied(applied) => applied,
    };
    activate(host);
    let continuation = applied.effects.iter().find_map(|effect| match effect {
        Effect::Compact { continuation, .. } => *continuation,
        _ => None,
    });
    for record in applied.records {
        let owner = host.owner();
        owner.requests.committed(&record.entry);
        let change = owner.lifecycle.committed(&record.entry);
        host.record(&record, change, continuation);
    }
    if cancelled() {
        host.cancel_admitted();
    }
    for effect in applied.effects {
        match effect {
            Effect::CallModel { turn, attempt } => host.request(turn, attempt, None),
            Effect::CancelActive { turn } => host.cancel_active(turn),
            Effect::Compact {
                instructions,
                continuation: Some(turn),
            } => host.request(
                turn,
                ion_session::AttemptId(1),
                Some(continuation_instructions(instructions)),
            ),
            Effect::Compact {
                instructions,
                continuation: None,
            } => host.compact(instructions).await?,
            Effect::RunTools {
                calls, operator, ..
            } => {
                // Preflight room belongs to this commit alone. Neither operator
                // commands nor recovered calls inherit model approval.
                let (admission, room) = if operator {
                    (Admission::Operator, Room::new(VIEW_LIMIT))
                } else if let Some(room) = approved.take() {
                    (Admission::Approved, room)
                } else {
                    (Admission::Recorded, host.estimate().await?)
                };
                let calls = calls.into_iter().map(|call| {
                    let group = host.parallel_group(&call.tool);
                    (call, group)
                });
                let batch = Batch::new(calls, admission, room);
                host.batch(batch);
            }
        }
    }
    Ok(None)
}
