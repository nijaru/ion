mod tools;

use ion_wire::{ContentPart, ImageData, Message, ModelRef, Response, Role, StopReason, WireError};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::journal::{calls, receipt};
use crate::{
    ActiveTurnSummary, ArtifactRef, AttemptId, CommitPlan, Entry, JournalHead, OccurrenceId,
    Record, ReplayPolicy, RequestKey, Seq, ToolStatus, TurnId, TurnOutcome, WallMs,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    model: ModelRef,
    tool_names: Vec<String>,
    hash: [u8; 32],
}

impl Authority {
    pub fn new(model: ModelRef, mut tool_names: Vec<String>) -> Self {
        tool_names.sort_unstable();
        tool_names.dedup();
        let mut hash = Sha256::new();
        hash.update(b"ion authority v1\0");
        hash.update(serde_json::json!([model, tool_names]).to_string());
        Self {
            model,
            tool_names,
            hash: hash.finalize().into(),
        }
    }

    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    pub fn tool_names(&self) -> &[String] {
        &self.tool_names
    }

    pub fn hash(&self) -> [u8; 32] {
        self.hash
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchedCall {
    pub occ: OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
    pub replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Submit {
        key: Option<RequestKey>,
        input: Message,
        authority: Authority,
        wall_ms: WallMs,
    },
    Steer {
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
        wall_ms: WallMs,
    },
    Resume {
        authority: Authority,
        wall_ms: WallMs,
    },
    ModelDone {
        attempt: AttemptId,
        resp: Response,
        replay_for: Vec<(String, ReplayPolicy)>,
        wall_ms: WallMs,
    },
    ModelFailed {
        attempt: AttemptId,
        err: WireError,
        wall_ms: WallMs,
    },
    ToolObserved {
        occ: OccurrenceId,
        call_id: String,
        tool: String,
        status: ToolStatus,
        model_view: String,
        artifact: Option<ArtifactRef>,
        images: Vec<ImageData>,
        wall_ms: WallMs,
    },
    StopRequested {
        wall_ms: WallMs,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    CallModel {
        turn: TurnId,
        attempt: AttemptId,
    },
    RunTools {
        turn: TurnId,
        calls: Vec<DispatchedCall>,
    },
    CancelActive {
        turn: TurnId,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Step {
    pub plan: Option<CommitPlan>,
    pub effects: Vec<Effect>,
    pub settled: Option<TurnOutcome>,
    pub receipt: Option<TurnId>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MachineError {
    #[error("turn is already active: {0:?}")]
    TurnActive(TurnId),
    #[error("no active turn")]
    NoActiveTurn,
    #[error("stale turn: expected {expected:?}, active {active:?}")]
    StaleTurn {
        expected: TurnId,
        active: Option<TurnId>,
    },
    #[error("stale model attempt")]
    StaleAttempt,
    #[error("authority does not match the active turn")]
    AuthorityMismatch,
    #[error("request key already used for different input: {0:?}")]
    KeyConflict(RequestKey),
    #[error("invalid event: {0}")]
    InvalidEvent(String),
}

pub struct TurnMachine;

impl TurnMachine {
    pub fn step(head: &JournalHead, records: &[Record], ev: Event) -> Result<Step, MachineError> {
        match ev {
            Event::Submit {
                key,
                input,
                authority,
                wall_ms,
            } => {
                if let Some(step) = duplicate(records, key.as_ref(), &input)? {
                    return Ok(step);
                }
                if let Some(active) = &head.active {
                    return Err(MachineError::TurnActive(active.turn));
                }
                let turn = head.next_turn;
                if turn.0 == u64::MAX {
                    return Err(invalid("turn ID exhausted"));
                }
                let mut step = Step::new(
                    head.rev,
                    vec![
                        Entry::TurnStarted {
                            turn,
                            key,
                            input,
                            wall_ms,
                        },
                        // Binding authority in the admission commit makes the first dispatch recoverable.
                        Entry::TurnResumed {
                            turn,
                            authority_hash: authority.hash(),
                            wall_ms,
                        },
                    ],
                );
                step.receipt = Some(turn);
                step.model(turn, AttemptId(1));
                Ok(step)
            }
            Event::Steer {
                turn,
                key,
                input,
                wall_ms,
            } => {
                let active = head.active.as_ref().map(|active| active.turn);
                if active != Some(turn) {
                    return Err(MachineError::StaleTurn {
                        expected: turn,
                        active,
                    });
                }
                if let Some(step) = duplicate(records, key.as_ref(), &input)? {
                    return Ok(step);
                }
                if head.active.as_ref().is_some_and(|active| active.stopping) {
                    return Err(invalid("turn is stopping"));
                }
                let mut step = Step::new(
                    head.rev,
                    vec![Entry::SteerAdmitted {
                        turn,
                        key,
                        input,
                        wall_ms,
                    }],
                );
                step.receipt = Some(turn);
                Ok(step)
            }
            ev => {
                let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
                Self::advance(head, active, records, ev)
            }
        }
    }

    fn advance(
        head: &JournalHead,
        active: &ActiveTurnSummary,
        records: &[Record],
        ev: Event,
    ) -> Result<Step, MachineError> {
        let turn = active.turn;
        let mut step = Step::new(head.rev, Vec::new());
        match ev {
            Event::ModelDone {
                attempt,
                resp,
                replay_for,
                wall_ms,
            } => {
                require_attempt(active, attempt)?;
                return model_done(head, records, active, attempt, resp, replay_for, wall_ms);
            }
            Event::ModelFailed {
                attempt,
                err,
                wall_ms,
            } => {
                require_attempt(active, attempt)?;
                let outcome = if active.stopping {
                    TurnOutcome::Stopped
                } else {
                    TurnOutcome::Failed(err.to_string())
                };
                step.end(turn, outcome, wall_ms);
            }
            Event::Resume { authority, wall_ms } => {
                return tools::resume(head, active, authority, wall_ms);
            }
            Event::StopRequested { wall_ms } => return Ok(tools::stop(head.rev, active, wall_ms)),
            Event::ToolObserved {
                occ,
                call_id,
                tool,
                status,
                model_view,
                artifact,
                images,
                wall_ms,
            } => {
                let matches = active
                    .pending_intents
                    .iter()
                    .any(|p| p.occ == occ && p.call_id == call_id && p.tool == tool);
                if !matches {
                    return Err(invalid("tool observation does not match a pending intent"));
                }
                step.push(Entry::ToolResult {
                    turn,
                    occ,
                    call_id,
                    tool,
                    status,
                    model_view,
                    artifact,
                    images,
                });
                tools::after_observation(&mut step, active, wall_ms);
            }
            Event::Submit { .. } | Event::Steer { .. } => {
                return Err(invalid("unexpected admission"));
            }
        }
        Ok(step)
    }
}

fn duplicate(
    records: &[Record],
    key: Option<&RequestKey>,
    input: &Message,
) -> Result<Option<Step>, MachineError> {
    let Some(rec) = key.and_then(|key| receipt(records, key)) else {
        return Ok(None);
    };
    if rec.input_hash != crate::journal::input_hash(input) {
        return Err(MachineError::KeyConflict(rec.key));
    }
    Ok(Some(Step {
        receipt: Some(rec.turn),
        ..Step::default()
    }))
}

fn require_attempt(active: &ActiveTurnSummary, attempt: AttemptId) -> Result<(), MachineError> {
    if active.in_flight_attempt != Some(attempt) {
        return Err(MachineError::StaleAttempt);
    }
    Ok(())
}

fn model_done(
    head: &JournalHead,
    records: &[Record],
    active: &ActiveTurnSummary,
    attempt: AttemptId,
    mut resp: Response,
    replay_for: Vec<(String, ReplayPolicy)>,
    wall_ms: WallMs,
) -> Result<Step, MachineError> {
    let turn = active.turn;
    if active.stopping || resp.stop == StopReason::MaxTokens {
        resp.parts
            .retain(|part| matches!(part, ContentPart::Text(_)));
    }
    let msg = Message {
        role: Role::Assistant,
        parts: resp.parts,
    };
    let batch = if active.stopping {
        Vec::new()
    } else {
        let n = msg
            .parts
            .iter()
            .filter(|part| matches!(part, ContentPart::ToolCall { .. }))
            .count();
        if n > usize::from(u16::MAX) + 1 {
            return Err(invalid("tool batch exceeds occurrence capacity"));
        }
        let seq = Seq(head
            .rev
            .0
            .checked_add(1)
            .ok_or_else(|| invalid("sequence exhausted"))?);
        calls(seq, &msg).collect()
    };
    let mut step = Step::new(head.rev, Vec::new());
    if !active.stopping || !msg.parts.is_empty() {
        step.push(Entry::AssistantCommitted {
            turn,
            attempt,
            msg,
            stop: resp.stop.clone(),
            usage: resp.usage,
            response_id: resp.response_id,
        });
    }
    if active.stopping {
        step.end(turn, TurnOutcome::Stopped, wall_ms);
        return Ok(step);
    }

    if !batch.is_empty() {
        next(attempt)?;
        let replay: std::collections::HashMap<_, _> = replay_for.into_iter().collect();
        let calls = batch
            .into_iter()
            .map(|call| {
                let policy = replay.get(&call.tool).copied().unwrap_or_default();
                tools::dispatch(&mut step, turn, call, policy)
            })
            .collect();
        step.effects.push(Effect::RunTools { turn, calls });
        return Ok(step);
    }

    let outcome = match resp.stop {
        StopReason::MaxTokens => TurnOutcome::MaxTokens,
        StopReason::ContentFilter => TurnOutcome::Failed("model response filtered".into()),
        StopReason::ToolUse => TurnOutcome::Failed("model requested tools without a call".into()),
        StopReason::Other(reason) => TurnOutcome::Failed(reason),
        StopReason::EndTurn if has_steer(records, turn) => {
            step.model(turn, next(attempt)?);
            return Ok(step);
        }
        StopReason::EndTurn => TurnOutcome::Completed,
    };
    step.end(turn, outcome, wall_ms);
    Ok(step)
}

fn has_steer(records: &[Record], turn: TurnId) -> bool {
    for rec in records.iter().rev() {
        match rec.entry {
            Entry::SteerAdmitted { turn: t, .. } if t == turn => return true,
            Entry::TurnStarted { .. }
            | Entry::TurnResumed { .. }
            | Entry::AssistantCommitted { .. }
            | Entry::ToolResult { .. } => return false,
            _ => {}
        }
    }
    false
}

fn invalid(msg: &str) -> MachineError {
    MachineError::InvalidEvent(msg.into())
}

fn next(attempt: AttemptId) -> Result<AttemptId, MachineError> {
    attempt
        .0
        .checked_add(1)
        .map(AttemptId)
        .ok_or_else(|| invalid("attempt ID exhausted"))
}

impl Step {
    fn new(rev: Seq, entries: Vec<Entry>) -> Self {
        Self {
            plan: Some(CommitPlan {
                expected_rev: rev,
                entries,
            }),
            ..Self::default()
        }
    }

    fn push(&mut self, entry: Entry) {
        if let Some(plan) = &mut self.plan {
            plan.entries.push(entry);
        }
    }

    fn model(&mut self, turn: TurnId, attempt: AttemptId) {
        self.effects.push(Effect::CallModel { turn, attempt });
    }

    fn end(&mut self, turn: TurnId, outcome: TurnOutcome, wall_ms: WallMs) {
        self.push(Entry::TurnEnded {
            turn,
            outcome: outcome.clone(),
            wall_ms,
        });
        self.settled = Some(outcome);
    }
}
