//! Decisions at the journal boundary. No executor, writer or resource handles.
use super::{
    Admission, Batch, Requests, Room, VIEW_LIMIT,
    lifecycle::{Change, Lifecycle, Output},
};
use ion_session::{
    AttemptId, Authority, Committed, Effect, Event, ExecutionId, JournalHead, KeyReceipt,
    MachineError, Step, TurnId, TurnMachine, WallMs,
};

#[derive(Debug)]
pub enum Refusal {
    Machine(MachineError),
    Cancelled,
    Passive(TurnId),
    NoModel,
    PausedModelUnavailable,
    Compacting,
    Restoring,
    RecoveryCancelled,
}

impl From<MachineError> for Refusal {
    fn from(error: MachineError) -> Self {
        Self::Machine(error)
    }
}

pub enum Stop<R> {
    Auxiliary(R),
    Record(Step),
    Joining,
    Idle,
}

/// A checked target cannot outlive the snapshot used to authorize it.
pub struct Resume<'a> {
    head: &'a JournalHead,
    target: ExecutionId,
    source: Source<'a>,
}

enum Source<'a> {
    Operator(&'a Authority),
    Model(&'a Authority),
}

impl Resume<'_> {
    pub fn restore(
        &self,
        model: &ion_ai::ModelRef,
        supported: impl FnOnce() -> bool,
    ) -> Result<Option<Vec<String>>, MachineError> {
        let Source::Model(auth) = self.source else {
            return Ok(None);
        };
        if auth.model() != model || !supported() {
            return Err(MachineError::AuthorityMismatch);
        }
        Ok(Some(auth.tools().iter().map(|t| t.name.clone()).collect()))
    }

    pub fn step<E: From<MachineError>>(
        self,
        prepare: impl FnOnce() -> Result<Authority, E>,
        wall_ms: WallMs,
    ) -> Result<(TurnId, Step), E> {
        let authority = match self.source {
            Source::Operator(auth) => auth.clone(),
            Source::Model(_) => prepare()?,
        };
        let turn = self.target.turn;
        let event = Event::Resume {
            target: self.target,
            authority,
            wall_ms,
        };
        Ok((turn, TurnMachine::step(self.head, None, event)?))
    }
}

impl Owner {
    pub fn running(&self) -> bool {
        self.lifecycle.current().is_some()
    }

    /// Probe the provider only for fresh submits, after sampling cancellation.
    pub fn admit(
        &self,
        head: &JournalHead,
        receipt: Option<&KeyReceipt>,
        event: Event,
        cancelled: bool,
        compacting: bool,
        available: impl FnOnce() -> bool,
    ) -> Result<(TurnId, Step), Refusal> {
        if receipt.is_none() {
            if cancelled {
                return Err(Refusal::Cancelled);
            }
            if matches!(
                event,
                Event::Submit { .. } | Event::SubmitImage { .. } | Event::Operator { .. }
            ) && head.active.is_none()
                && let Some(turn) = self.lifecycle.unsettled()
            {
                return Err(MachineError::TurnActive(turn).into());
            }
            match &event {
                Event::Submit { .. } | Event::SubmitImage { .. } => {
                    if let Some(active) = &head.active
                        && !self.running()
                    {
                        return Err(Refusal::Passive(active.turn));
                    }
                    if !available() {
                        return Err(Refusal::NoModel);
                    }
                }
                Event::Steer { turn, .. }
                    if !self.running() && head.active.as_ref().is_some_and(|a| a.turn == *turn) =>
                {
                    return Err(Refusal::Passive(*turn));
                }
                _ => {}
            }
        }
        let step = TurnMachine::step(head, receipt, event)?;
        let turn = step
            .receipt()
            .ok_or_else(|| MachineError::InvalidEvent("missing admission receipt".into()))?;
        if compacting && head.active.is_none() && !matches!(step, Step::Existing(_)) {
            return Err(Refusal::Compacting);
        }
        Ok((turn, step))
    }

    pub fn passive<'a>(&self, head: &'a JournalHead) -> Option<&'a Authority> {
        let active = head.active.as_ref()?;
        if self.running() || active.is_operator() {
            return None;
        }
        active.authority()
    }

    pub fn recovery<'a>(
        &self,
        head: &'a JournalHead,
        target: ExecutionId,
        cancelled: bool,
        restoring: bool,
        available: impl FnOnce() -> bool,
    ) -> Result<Option<Resume<'a>>, Refusal> {
        if cancelled {
            return Err(Refusal::RecoveryCancelled);
        }
        if restoring {
            return Err(Refusal::Restoring);
        }
        target.check_session(head)?;
        let Some(active) = &head.active else {
            return Ok(None);
        };
        if self.running() {
            return Err(MachineError::TurnActive(active.turn).into());
        }
        target.check(head)?;
        let auth = active.authority().ok_or(MachineError::AuthorityMismatch)?;
        let source = if active.is_operator() {
            Source::Operator(auth)
        } else {
            // A durable stop resolves outstanding intents and ends the turn in
            // the resume commit. It still needs matching authority, not inference.
            if !active.stopping && !available() {
                return Err(Refusal::PausedModelUnavailable);
            }
            Source::Model(auth)
        };
        Ok(Some(Resume {
            head,
            target,
            source,
        }))
    }

    pub fn stop<R>(
        &self,
        head: &JournalHead,
        auxiliary: Option<R>,
        joining: bool,
        now: impl FnOnce() -> WallMs,
    ) -> Result<Stop<R>, Refusal> {
        if let Some(cancel) = auxiliary {
            return Ok(Stop::Auxiliary(cancel));
        }
        if let Some(target) = ExecutionId::current(head) {
            if !self.running() {
                return Err(Refusal::Passive(target.turn));
            }
            let event = Event::StopRequested {
                target,
                wall_ms: now(),
            };
            return Ok(Stop::Record(TurnMachine::step(head, None, event)?));
        }
        Ok(if joining { Stop::Joining } else { Stop::Idle })
    }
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

pub enum Update {
    Event(Event),
    Model {
        model: super::Model,
        wall_ms: WallMs,
    },
    ApplyPendingSteering {
        turn: TurnId,
        attempt: AttemptId,
    },
    RecordModelContext {
        turn: TurnId,
        attempt: AttemptId,
        change: ion_ai::ContextChange,
    },
}

impl From<Event> for Update {
    fn from(event: Event) -> Self {
        Self::Event(event)
    }
}

impl Update {
    pub(super) fn model(
        attempt: &super::driver::Attempt,
        wall_ms: WallMs,
        result: Result<super::Model, ion_ai::WireError>,
    ) -> Self {
        match result {
            Ok(model) => Self::Model { model, wall_ms },
            Err(err) => Event::ModelFailed {
                turn: attempt.turn,
                attempt: attempt.id,
                err,
                wall_ms,
            }
            .into(),
        }
    }

    pub fn step(self, head: &JournalHead) -> Result<Prepared<Step>, MachineError> {
        let step = match self {
            Self::Event(event) => TurnMachine::step(head, None, event)?,
            Self::ApplyPendingSteering { turn, attempt } => {
                TurnMachine::apply_pending_steering(head, turn, attempt)?
            }
            Self::RecordModelContext {
                turn,
                attempt,
                change,
            } => TurnMachine::record_model_context(head, turn, attempt, change)?,
            Self::Model { model, wall_ms } => {
                // Check the original attempt even if the host returned a delayed reply.
                let event = Event::ModelDone {
                    turn: model.origin.turn,
                    attempt: model.origin.attempt,
                    resp: model.response,
                    rejected: model.rejected,
                    wall_ms,
                };
                let step = TurnMachine::step(head, None, event)?;
                // A stop racing preflight discards the calls and their descriptions together.
                let value = if head.active.as_ref().is_some_and(|a| a.stopping) {
                    step
                } else {
                    step.with_tool_facts(model.facts)?
                };
                return Ok(Prepared {
                    value,
                    room: Some(model.room),
                });
            }
        };
        Ok(step.into())
    }
}

/// The allowance cannot be detached from the response that earned it.
pub struct Prepared<T> {
    value: T,
    room: Option<Room>,
}

impl<T> From<T> for Prepared<T> {
    fn from(value: T) -> Self {
        Self { value, room: None }
    }
}

impl Prepared<Step> {
    /// Carry model preflight through the exclusive writer's acknowledgement.
    /// See [Step::commit_with] for custody and cancellation requirements.
    pub async fn commit_with<W: 'static, E>(
        self,
        writer: W,
        append: impl AsyncFnOnce(
            &mut W,
            ion_session::CommitPlan,
        ) -> Result<ion_session::CommitOutcome, E>,
    ) -> Result<(W, Prepared<Committed>), E> {
        let (writer, value) = self.value.commit_with(writer, append).await?;
        Ok((
            writer,
            Prepared {
                value,
                room: self.room,
            },
        ))
    }

    pub fn commit<E>(
        self,
        write: impl FnOnce(ion_session::CommitPlan) -> Result<ion_session::CommitOutcome, E>,
    ) -> Result<Prepared<Committed>, E> {
        Ok(Prepared {
            value: self.value.commit_sync(write)?,
            room: self.room,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Disposition<T = ()> {
    Applied(T),
    Existing(KeyReceipt),
    Noop,
}

pub type Installation = Disposition<Installed>;

impl Disposition {
    pub(crate) fn require_applied(self) -> Result<(), ion_session::JournalError> {
        match self {
            Self::Applied(()) => Ok(()),
            Self::Existing(_) | Self::Noop => Err(ion_session::JournalError::InvalidTransition(
                "expected a newly applied update".into(),
            )),
        }
    }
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
    pub changes: Vec<Change>,
    pub stop: bool,
    pub signal: Option<Signal>,
}

impl Owner {
    pub fn recovered(output: Output) -> Self {
        Self {
            lifecycle: Lifecycle::recovered(output),
            ..Self::default()
        }
    }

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

    /// Publish changes in order before servicing the guard and host signal.
    /// A duplicate or no-op returns its receipt without activating a profile.
    pub fn install(&mut self, commit: Prepared<Committed>, cancelled: bool) -> Installation {
        let applied = match commit.value {
            Committed::Existing(receipt) => return Installation::Existing(receipt),
            Committed::Noop => return Installation::Noop,
            Committed::Applied(applied) => applied,
        };
        for record in &applied.records {
            self.requests.committed(&record.entry);
        }
        let mut installed = Installed {
            changes: self.lifecycle.committed(&applied.records),
            // Recovery can settle a lost turn without starting another worker.
            stop: cancelled && self.running(),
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
