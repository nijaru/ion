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
    pending: Option<Pending>,
    pub requests: Requests,
    pub lifecycle: Lifecycle,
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

/// The allowance cannot be detached from the response that earned it.
pub struct Update<T = Event> {
    value: T,
    room: Option<Room>,
}

impl<T> From<T> for Update<T> {
    fn from(value: T) -> Self {
        Self { value, room: None }
    }
}

impl Update<Event> {
    pub(super) fn model(
        attempt: &super::driver::Attempt,
        now: WallMs,
        result: Result<super::Model, ion_ai::WireError>,
        room: Option<Room>,
    ) -> Self {
        Self {
            value: super::model_event(now, attempt.turn, attempt.id, result),
            room,
        }
    }

    pub fn event(&self) -> &Event {
        &self.value
    }

    pub fn step(self, head: &JournalHead) -> Result<Update<Step>, MachineError> {
        Ok(Update {
            value: TurnMachine::step(head, None, self.value)?,
            room: self.room,
        })
    }
}

impl Update<Step> {
    /// Carry model preflight through the exclusive writer's acknowledgement.
    /// See [Step::commit_with] for custody and cancellation requirements.
    pub async fn commit_with<W: 'static, E>(
        self,
        writer: W,
        append: impl AsyncFnOnce(
            &mut W,
            ion_session::CommitPlan,
        ) -> Result<ion_session::CommitOutcome, E>,
    ) -> Result<(W, Update<Committed>), E> {
        let (writer, value) = self.value.commit_with(writer, append).await?;
        Ok((
            writer,
            Update {
                value,
                room: self.room,
            },
        ))
    }

    pub fn commit<E>(
        self,
        write: impl FnOnce(ion_session::CommitPlan) -> Result<ion_session::CommitOutcome, E>,
    ) -> Result<Update<Committed>, E> {
        Ok(Update {
            value: self.value.commit_sync(write)?,
            room: self.room,
        })
    }
}

pub enum Installation {
    Applied(Installed),
    Existing(KeyReceipt),
    Noop,
}

pub(super) enum Pending {
    Request(TurnId, ion_session::AttemptId, Option<String>),
    Batch(Batch),
    Recorded(Vec<ion_session::DispatchedCall>),
}

pub enum Signal {
    Cancel(TurnId),
    Compact(Option<String>),
}

pub struct Installed {
    pub records: Vec<(Record, Change)>,
    pub continuation: Option<TurnId>,
    pub stop: bool,
    pub signal: Option<Signal>,
}

impl Owner {
    pub fn ready(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn take(&mut self) -> Option<Pending> {
        self.pending.take()
    }

    fn schedule(&mut self, work: Pending) {
        assert!(self.pending.is_none(), "undispatched work");
        self.pending = Some(work);
    }

    /// Publish records in order before servicing the guard and host signal.
    /// A duplicate or no-op returns its receipt without activating a profile.
    pub fn install(&mut self, commit: Update<Committed>, cancelled: bool) -> Installation {
        let applied = match commit.value {
            Committed::Existing(receipt) => return Installation::Existing(receipt),
            Committed::Noop => return Installation::Noop,
            Committed::Applied(applied) => applied,
        };
        let records = applied
            .records
            .into_iter()
            .map(|record| {
                self.requests.committed(&record.entry);
                let change = self.lifecycle.committed(&record.entry);
                (record, change)
            })
            .collect();
        let mut installed = Installed {
            records,
            continuation: None,
            // Recovery can settle a lost turn without starting another worker.
            stop: cancelled && self.lifecycle.active(),
            signal: None,
        };
        // Stop and steering can commit while work is waiting for dispatch.
        // Neither consumes the pending attempt or its tool allowance.
        match applied.effect {
            None => {}
            Some(Effect::CancelActive { turn }) => installed.signal = Some(Signal::Cancel(turn)),
            Some(Effect::Compact {
                instructions,
                continuation: None,
            }) => {
                installed.signal = Some(Signal::Compact(instructions));
            }
            Some(Effect::Compact {
                instructions,
                continuation: Some(turn),
            }) => {
                installed.continuation = Some(turn);
                self.schedule(Pending::Request(
                    turn,
                    ion_session::AttemptId(1),
                    Some(continuation_instructions(instructions)),
                ));
            }
            Some(Effect::CallModel { turn, attempt }) => {
                self.schedule(Pending::Request(turn, attempt, None));
            }
            Some(Effect::RunTools {
                calls, operator, ..
            }) => {
                self.schedule(if operator {
                    Pending::Batch(Batch::new(
                        calls,
                        Admission::Operator,
                        Room::new(VIEW_LIMIT),
                    ))
                } else if let Some(room) = commit.room {
                    Pending::Batch(Batch::new(calls, Admission::Approved, room))
                } else {
                    Pending::Recorded(calls)
                });
            }
        }
        Installation::Applied(installed)
    }
}
