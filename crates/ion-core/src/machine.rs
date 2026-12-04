mod model;
mod tools;

use ion_wire::{ImageData, Message, ModelRef, Response, Role, WireError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::journal::{AdmissionKind, input_hash};
use crate::{
    ActiveTurnSummary, ArtifactRef, AttemptId, CommitPlan, Entry, JournalHead, KeyReceipt,
    OccurrenceId, ReplayPolicy, RequestKey, Seq, ToolStatus, TurnId, TurnOutcome, WallMs,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFingerprint {
    pub name: String,
    pub schema_hash: [u8; 32],
    pub replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authority {
    model: ModelRef,
    tools: Vec<ToolFingerprint>,
}

impl Authority {
    pub fn new(model: ModelRef, mut tools: Vec<ToolFingerprint>) -> Self {
        tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Self { model, tools }
    }

    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    pub fn tools(&self) -> &[ToolFingerprint] {
        &self.tools
    }

    pub fn hash(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"ion authority v2\0");
        hash.update(serde_json::json!([self.model, self.tools]).to_string());
        hash.finalize().into()
    }

    pub(crate) fn valid(&self) -> bool {
        self.tools.iter().all(|tool| !tool.name.is_empty())
            && self
                .tools
                .windows(2)
                .all(|pair| pair[0].name < pair[1].name)
    }

    pub(crate) fn policy(&self, name: &str) -> Option<ReplayPolicy> {
        let i = self
            .tools
            .binary_search_by(|tool| tool.name.as_str().cmp(name))
            .ok()?;
        Some(self.tools[i].replay)
    }
}

/// The execution owner attests that the named generation can no longer run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// The driver attests that the named generation no longer owns live execution.
pub enum RecoveryProof {
    CustodyLost { turn: TurnId, generation: u64 },
    Joined { turn: TurnId, generation: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchedCall {
    pub generation: u64,
    pub occ: OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
    pub replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedCall {
    pub idx: u16,
    pub reason: String,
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
        proof: RecoveryProof,
        authority: Authority,
        wall_ms: WallMs,
    },
    ModelDone {
        turn: TurnId,
        attempt: AttemptId,
        resp: Response,
        rejected: Vec<RejectedCall>,
        wall_ms: WallMs,
    },
    ModelFailed {
        turn: TurnId,
        attempt: AttemptId,
        err: WireError,
        wall_ms: WallMs,
    },
    ToolObserved {
        generation: u64,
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
    #[error("stale execution generation")]
    StaleGeneration,
    #[error("authority does not match the active turn")]
    AuthorityMismatch,
    #[error("request key already used for different input: {0:?}")]
    KeyConflict(RequestKey),
    #[error("invalid event: {0}")]
    InvalidEvent(String),
}

pub struct TurnMachine;

impl TurnMachine {
    pub fn step(
        head: &JournalHead,
        receipt: Option<&KeyReceipt>,
        ev: Event,
    ) -> Result<Step, MachineError> {
        match ev {
            Event::Submit {
                key,
                input,
                authority,
                wall_ms,
            } => {
                if let Some(step) = duplicate(receipt, key.as_ref(), AdmissionKind::Start, &input)?
                {
                    return Ok(step);
                }
                if let Some(active) = &head.active {
                    return Err(MachineError::TurnActive(active.turn));
                }
                if !authority.valid() || input.role != Role::User {
                    return Err(invalid("invalid authority or input"));
                }
                let turn = head.next_turn;
                if turn.0 == u64::MAX {
                    return Err(invalid("turn ID exhausted"));
                }
                let mut step = PlanBuilder::new(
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
                            authority,
                            generation: 1,
                            wall_ms,
                        },
                    ],
                );
                step.receipt = Some(turn);
                step.model(turn, AttemptId(1));
                Ok(step.build())
            }
            Event::Steer {
                turn,
                key,
                input,
                wall_ms,
            } => {
                let existing =
                    duplicate(receipt, key.as_ref(), AdmissionKind::Steer(turn), &input)?;
                require_turn(head, turn)?;
                if let Some(step) = existing {
                    return Ok(step);
                }
                if input.role != Role::User {
                    return Err(invalid("invalid steering input"));
                }
                if head.active.as_ref().is_some_and(|active| active.stopping) {
                    return Err(invalid("turn is stopping"));
                }
                let mut step = PlanBuilder::new(
                    head.rev,
                    vec![Entry::SteerAdmitted {
                        turn,
                        key,
                        input,
                        wall_ms,
                    }],
                );
                step.receipt = Some(turn);
                Ok(step.build())
            }
            ev => {
                if let Event::ModelDone { turn, .. } | Event::ModelFailed { turn, .. } = &ev {
                    require_turn(head, *turn)?;
                }
                let active = head.active.as_ref().ok_or(MachineError::NoActiveTurn)?;
                Self::advance(head, active, ev)
            }
        }
    }

    fn advance(
        head: &JournalHead,
        active: &ActiveTurnSummary,
        ev: Event,
    ) -> Result<Step, MachineError> {
        let turn = active.turn;
        let mut step = PlanBuilder::new(head.rev, Vec::new());
        match ev {
            Event::ModelDone {
                attempt,
                resp,
                rejected,
                wall_ms,
                ..
            } => {
                require_attempt(active, attempt)?;
                return model::done(head, active, attempt, resp, rejected, wall_ms);
            }
            Event::ModelFailed {
                attempt,
                err,
                wall_ms,
                ..
            } => {
                require_attempt(active, attempt)?;
                let outcome = if active.stopping {
                    TurnOutcome::Stopped
                } else {
                    TurnOutcome::Failed(err.to_string())
                };
                step.push(Entry::ModelAborted { turn, attempt });
                step.end(turn, outcome, wall_ms);
            }
            Event::Resume {
                proof,
                authority,
                wall_ms,
            } => {
                return tools::resume(head, active, proof, authority, wall_ms);
            }
            Event::StopRequested { wall_ms } => return Ok(tools::stop(head.rev, active, wall_ms)),
            Event::ToolObserved {
                generation,
                occ,
                call_id,
                tool,
                status,
                model_view,
                artifact,
                images,
                wall_ms,
            } => {
                if generation != active.generation {
                    return Err(MachineError::StaleGeneration);
                }
                let intent = active
                    .pending_intents
                    .get(&occ)
                    .filter(|p| p.call_id == call_id && p.tool == tool)
                    .ok_or_else(|| invalid("tool observation does not match a pending intent"))?;
                if intent.generation != generation {
                    return Err(MachineError::StaleGeneration);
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
                tools::after_observation(&mut step, active, wall_ms)?;
            }
            Event::Submit { .. } | Event::Steer { .. } => {
                return Err(invalid("unexpected admission"));
            }
        }
        Ok(step.build())
    }
}

fn duplicate(
    receipt: Option<&KeyReceipt>,
    key: Option<&RequestKey>,
    kind: AdmissionKind,
    input: &Message,
) -> Result<Option<Step>, MachineError> {
    let Some(rec) = receipt.filter(|rec| key == Some(&rec.key)) else {
        return Ok(None);
    };
    if rec.input_hash != input_hash(kind, input) {
        return Err(MachineError::KeyConflict(rec.key.clone()));
    }
    Ok(Some(Step {
        receipt: Some(rec.turn),
        ..Step::default()
    }))
}

fn require_turn(head: &JournalHead, turn: TurnId) -> Result<(), MachineError> {
    let active = head.active.as_ref().map(|a| a.turn);
    if active == Some(turn) {
        Ok(())
    } else {
        Err(MachineError::StaleTurn {
            expected: turn,
            active,
        })
    }
}

fn require_attempt(active: &ActiveTurnSummary, attempt: AttemptId) -> Result<(), MachineError> {
    if active.in_flight_attempt != Some(attempt) {
        return Err(MachineError::StaleAttempt);
    }
    Ok(())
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

struct PlanBuilder {
    plan: CommitPlan,
    effects: Vec<Effect>,
    settled: Option<TurnOutcome>,
    receipt: Option<TurnId>,
}

impl PlanBuilder {
    fn new(rev: Seq, entries: Vec<Entry>) -> Self {
        Self {
            plan: CommitPlan {
                expected_rev: rev,
                entries,
            },
            effects: Vec::new(),
            settled: None,
            receipt: None,
        }
    }

    fn push(&mut self, entry: Entry) {
        self.plan.entries.push(entry);
    }

    fn build(self) -> Step {
        Step {
            plan: Some(self.plan),
            effects: self.effects,
            settled: self.settled,
            receipt: self.receipt,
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
