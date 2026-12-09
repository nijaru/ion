//! Serializable driver state for hosted shells that suspend between effects.
//!
//! A Durable-Object/Lambda-style host cannot hold a `JournalHead` (it owns an
//! `Arc`) or a SQLite journal, so the driver carries a serde mirror of the head
//! plus the last admission receipt. `Driver::advance` mirrors `TurnMachine::step`
//! and applies the returned plan to the snapshot, so the host may serialize the
//! state and return at every suspension point before `Effect::CallModel` or
//! `Effect::RunTools`, then resume from the snapshot with the next event.

use std::sync::Arc;

use ion_wire::StopReason;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::journal::{ChildIntent, apply_entry, input_hash};
use crate::machine::{Effect, Event, MachineError, Step, TurnMachine};
use crate::{
    ActiveTurnSummary, AttemptId, Authority, CommitPlan, Entry, JournalHead, KeyReceipt,
    OccurrenceId, PendingIntent, PromptOrigin, QueuedCall, Record, ReplayPolicy, RequestKey, Seq,
    SessionId, TurnId, TurnOutcome, WallMs,
};

/// Serializable mirror of the admission receipt `TurnMachine::step` needs for
/// duplicate-key detection across process boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    key: RequestKey,
    seq: Seq,
    turn: TurnId,
    input_hash: [u8; 32],
    ended: Option<TurnOutcome>,
}

impl Receipt {
    fn to_key(&self) -> KeyReceipt {
        KeyReceipt {
            key: self.key.clone(),
            seq: self.seq,
            turn: self.turn,
            input_hash: self.input_hash,
            ended: self.ended.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Queued {
    call_id: String,
    tool: String,
    args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    generation: u64,
    call_id: String,
    tool: String,
    args: Value,
    replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Child {
    parent: OccurrenceId,
    root: OccurrenceId,
    generation: u64,
}

fn snap_active(a: &ActiveTurnSummary) -> Active {
    Active {
        turn: a.turn,
        prompt: a.prompt,
        next_attempt: a.next_attempt,
        stopping: a.stopping,
        generation: a.generation,
        pending_intents: a
            .pending_intents
            .iter()
            .map(|(occ, p)| {
                (
                    *occ,
                    Pending {
                        generation: p.generation,
                        call_id: p.call_id.clone(),
                        tool: p.tool.clone(),
                        args: p.args.clone(),
                        replay: p.replay,
                    },
                )
            })
            .collect(),
        children: a
            .children
            .iter()
            .map(|(occ, c)| {
                (
                    *occ,
                    Child {
                        parent: c.parent,
                        root: c.root,
                        generation: c.generation,
                    },
                )
            })
            .collect(),
        nested_roots: a.nested_roots.iter().copied().collect(),
        unstarted_calls: a
            .unstarted_calls
            .iter()
            .map(|(occ, c)| {
                (
                    *occ,
                    Queued {
                        call_id: c.call_id.clone(),
                        tool: c.tool.clone(),
                        args: c.args.clone(),
                    },
                )
            })
            .collect(),
        steer_pending: a.steer_pending,
        last_attempt_input_rev: a.last_attempt_input_rev,
        context_pruned: a.context_pruned,
        authority: a.authority.clone(),
        unrecovered: a.unrecovered,
        assistant_stop: a.assistant_stop.clone(),
        model_aborted: a.model_aborted,
        in_flight_attempt: a.in_flight_attempt,
    }
}

fn unsnap_active(a: &Active) -> ActiveTurnSummary {
    ActiveTurnSummary {
        turn: a.turn,
        prompt: a.prompt,
        next_attempt: a.next_attempt,
        stopping: a.stopping,
        generation: a.generation,
        pending_intents: a
            .pending_intents
            .iter()
            .map(|(occ, p)| {
                (
                    *occ,
                    Arc::new(PendingIntent {
                        occ: *occ,
                        call_id: p.call_id.clone(),
                        tool: p.tool.clone(),
                        args: p.args.clone(),
                        replay: p.replay,
                        generation: p.generation,
                    }),
                )
            })
            .collect(),
        children: a
            .children
            .iter()
            .map(|(occ, c)| {
                (
                    *occ,
                    ChildIntent {
                        parent: c.parent,
                        root: c.root,
                        generation: c.generation,
                    },
                )
            })
            .collect(),
        nested_roots: a.nested_roots.iter().copied().collect(),
        unstarted_calls: a
            .unstarted_calls
            .iter()
            .map(|(occ, c)| {
                (
                    *occ,
                    QueuedCall {
                        occ: *occ,
                        call_id: c.call_id.clone(),
                        tool: c.tool.clone(),
                        args: c.args.clone(),
                    },
                )
            })
            .collect(),
        steer_pending: a.steer_pending,
        last_attempt_input_rev: a.last_attempt_input_rev,
        context_pruned: a.context_pruned,
        authority: a.authority.clone(),
        unrecovered: a.unrecovered,
        assistant_stop: a.assistant_stop.clone(),
        model_aborted: a.model_aborted,
        in_flight_attempt: a.in_flight_attempt,
    }
}

/// Serde mirror of `ActiveTurnSummary` with the `Arc` unwrapped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Active {
    turn: TurnId,
    prompt: Option<PromptOrigin>,
    next_attempt: AttemptId,
    stopping: bool,
    generation: u64,
    // Vec, not BTreeMap: OccurrenceId is not a valid serde_json map key.
    pending_intents: Vec<(OccurrenceId, Pending)>,
    children: Vec<(OccurrenceId, Child)>,
    nested_roots: Vec<OccurrenceId>,
    unstarted_calls: Vec<(OccurrenceId, Queued)>,
    steer_pending: bool,
    last_attempt_input_rev: Seq,
    context_pruned: bool,
    authority: Option<Authority>,
    unrecovered: usize,
    assistant_stop: Option<StopReason>,
    model_aborted: bool,
    in_flight_attempt: Option<AttemptId>,
}

/// Serde mirror of `JournalHead` fields; no `Arc`, no SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Head {
    pub(crate) session: SessionId,
    pub(crate) rev: Seq,
    pub(crate) next_turn: TurnId,
    pub(crate) last_activity_ms: Option<WallMs>,
    pub(crate) active: Option<Active>,
    pub(crate) authority_hash: Option<[u8; 32]>,
    pub(crate) covered: Seq,
}

/// Resumable driver state: head snapshot plus the last admission receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverState {
    head: Head,
    receipt: Option<Receipt>,
}

impl DriverState {
    pub fn new(session: SessionId) -> Self {
        Self {
            head: Head {
                session,
                rev: Seq(0),
                next_turn: TurnId(1),
                last_activity_ms: None,
                active: None,
                authority_hash: None,
                covered: Seq(0),
            },
            receipt: None,
        }
    }

    /// Snapshot a live journal head so a hosted shell can take over custody.
    pub fn adopt(head: &JournalHead) -> Self {
        Self {
            head: Head {
                session: head.session.clone(),
                rev: head.rev,
                next_turn: head.next_turn,
                last_activity_ms: head.last_activity_ms,
                active: head.active.as_deref().map(snap_active),
                authority_hash: head.authority_hash,
                covered: head.covered,
            },
            receipt: None,
        }
    }

    /// Rebuild a live head for cross-checking against the real journal.
    pub fn head(&self) -> JournalHead {
        JournalHead {
            session: self.head.session.clone(),
            rev: self.head.rev,
            next_turn: self.head.next_turn,
            last_activity_ms: self.head.last_activity_ms,
            active: self
                .head
                .active
                .as_ref()
                .map(|a| Arc::new(unsnap_active(a))),
            authority_hash: self.head.authority_hash,
            covered: self.head.covered,
        }
    }
}

/// Sans-I/O driver: `advance` matches `TurnMachine::step` and keeps the
/// snapshot in lockstep with the plan the host commits.
pub struct Driver;

impl Driver {
    pub fn advance(state: &mut DriverState, ev: Event) -> Result<Step, MachineError> {
        let receipt = state.receipt.as_ref().map(Receipt::to_key);
        let step = TurnMachine::step(&state.head(), receipt.as_ref(), ev)?;
        if let Some(plan) = &step.plan {
            apply(state, plan)?;
        }
        Ok(step)
    }

    /// True when the host must serialize the state and return before running
    /// the effect: model dispatches and tool batches are the suspension points.
    pub fn suspends(step: &Step) -> bool {
        step.effects
            .iter()
            .any(|e| matches!(e, Effect::CallModel { .. } | Effect::RunTools { .. }))
    }
}

fn apply(state: &mut DriverState, plan: &CommitPlan) -> Result<(), MachineError> {
    let mut head = state.head();
    if head.rev != plan.expected_rev {
        return Err(invalid("driver state drifted from the commit plan"));
    }
    let mut seq = head.rev;
    for entry in &plan.entries {
        seq = seq
            .0
            .checked_add(1)
            .map(Seq)
            .ok_or_else(|| invalid("sequence exhausted"))?;
        let rec = Record {
            seq,
            entry: entry.clone(),
        };
        apply_entry(&mut head, &rec, |_| Ok(false))
            .map_err(|e| invalid(format!("journal transition: {e}")))?;
    }
    state.head = Head {
        session: head.session.clone(),
        rev: head.rev,
        next_turn: head.next_turn,
        last_activity_ms: head.last_activity_ms,
        active: head.active.as_deref().map(snap_active),
        authority_hash: head.authority_hash,
        covered: head.covered,
    };
    if let Some((key, kind, input, turn)) = plan.entries.iter().find_map(Entry::admission) {
        let seq = plan
            .expected_rev
            .0
            .checked_add(1)
            .map(Seq)
            .ok_or_else(|| invalid("sequence exhausted"))?;
        state.receipt = Some(Receipt {
            key: key.clone(),
            seq,
            turn,
            input_hash: input_hash(kind, input),
            ended: None,
        });
    }
    Ok(())
}

fn invalid(msg: impl std::fmt::Display) -> MachineError {
    MachineError::InvalidEvent(msg.to_string())
}
