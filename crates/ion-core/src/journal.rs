mod fold;
mod mem;

use ion_wire::{ImageData, Message, StopReason, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{ArtifactRef, AttemptId, OccurrenceId, RequestKey, Seq, SessionId, TurnId, WallMs};

pub(crate) use fold::calls;
pub use fold::fold_head;
pub use mem::MemJournal;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayPolicy {
    #[default]
    Unsafe,
    Idempotent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Ok,
    Error,
    Skipped,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnOutcome {
    Completed,
    Stopped,
    Failed(String),
    MaxTokens,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    TurnStarted {
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
        wall_ms: WallMs,
    },
    SteerAdmitted {
        turn: TurnId,
        key: Option<RequestKey>,
        input: Message,
        wall_ms: WallMs,
    },
    AssistantCommitted {
        turn: TurnId,
        attempt: AttemptId,
        msg: Message,
        stop: StopReason,
        usage: Option<Usage>,
        response_id: Option<String>,
    },
    ToolIntent {
        turn: TurnId,
        occ: OccurrenceId,
        call_id: String,
        tool: String,
        args: Value,
        replay: ReplayPolicy,
    },
    ToolResult {
        turn: TurnId,
        occ: OccurrenceId,
        call_id: String,
        tool: String,
        status: ToolStatus,
        model_view: String,
        artifact: Option<ArtifactRef>,
        images: Vec<ImageData>,
    },
    Compaction {
        covered_through: Seq,
        summary: String,
        pinned: Vec<String>,
    },
    TurnResumed {
        turn: TurnId,
        authority_hash: [u8; 32],
        wall_ms: WallMs,
    },
    TurnStopRequested {
        turn: TurnId,
        wall_ms: WallMs,
    },
    TurnEnded {
        turn: TurnId,
        outcome: TurnOutcome,
        wall_ms: WallMs,
    },
}

impl Entry {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::TurnStarted { .. } => "turn_started",
            Self::SteerAdmitted { .. } => "steer_admitted",
            Self::AssistantCommitted { .. } => "assistant_committed",
            Self::ToolIntent { .. } => "tool_intent",
            Self::ToolResult { .. } => "tool_result",
            Self::Compaction { .. } => "compaction",
            Self::TurnResumed { .. } => "turn_resumed",
            Self::TurnStopRequested { .. } => "turn_stop_requested",
            Self::TurnEnded { .. } => "turn_ended",
        }
    }

    pub(crate) fn admission(&self) -> Option<(&RequestKey, &Message, TurnId)> {
        match self {
            Self::TurnStarted {
                turn, key, input, ..
            }
            | Self::SteerAdmitted {
                turn, key, input, ..
            } => key.as_ref().map(|key| (key, input, *turn)),
            _ => None,
        }
    }

    pub(crate) fn activity(&self) -> Option<WallMs> {
        match self {
            Self::TurnStarted { wall_ms, .. }
            | Self::SteerAdmitted { wall_ms, .. }
            | Self::TurnResumed { wall_ms, .. }
            | Self::TurnStopRequested { wall_ms, .. }
            | Self::TurnEnded { wall_ms, .. } => Some(*wall_ms),
            _ => None,
        }
    }

    #[cfg(feature = "sqlite")]
    pub(crate) fn turn(&self) -> Option<TurnId> {
        match self {
            Self::TurnStarted { turn, .. }
            | Self::SteerAdmitted { turn, .. }
            | Self::AssistantCommitted { turn, .. }
            | Self::ToolIntent { turn, .. }
            | Self::ToolResult { turn, .. }
            | Self::TurnResumed { turn, .. }
            | Self::TurnStopRequested { turn, .. }
            | Self::TurnEnded { turn, .. } => Some(*turn),
            Self::Compaction { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub seq: Seq,
    pub entry: Entry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyReceipt {
    pub key: RequestKey,
    pub seq: Seq,
    pub turn: TurnId,
    pub input_hash: [u8; 32],
    pub ended: Option<TurnOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPlan {
    pub expected_rev: Seq,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JournalError {
    #[error("stale revision: expected {expected:?}, got {actual:?}")]
    StaleRev { expected: Seq, actual: Seq },
    #[error("commit outcome uncertain: {0}")]
    CommitUncertain(String),
    #[error("request key already used for different input: {key:?}")]
    KeyConflict { key: RequestKey },
    #[error("journal writer is fenced")]
    Fenced,
    #[error("journal storage: {0}")]
    Storage(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedCall {
    pub occ: OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingIntent {
    pub occ: OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
    pub replay: ReplayPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTurnSummary {
    pub turn: TurnId,
    pub next_attempt: AttemptId,
    pub stopping: bool,
    pub pending_intents: Vec<PendingIntent>,
    pub unstarted_calls: Vec<QueuedCall>,
    pub in_flight_attempt: Option<AttemptId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalHead {
    pub session: SessionId,
    pub rev: Seq,
    pub next_turn: TurnId,
    pub last_activity_ms: Option<WallMs>,
    pub active: Option<ActiveTurnSummary>,
    pub authority_hash: Option<[u8; 32]>,
}

pub trait Journal {
    fn head(&self) -> Result<JournalHead, JournalError>;
    fn commit(&mut self, plan: CommitPlan) -> Result<Seq, JournalError>;
    fn lookup_key(&self, key: &RequestKey) -> Result<Option<KeyReceipt>, JournalError>;
    fn records_from(&self, after: Seq, limit: usize) -> Result<Vec<Record>, JournalError>;
    fn all_records(&self) -> Result<Vec<Record>, JournalError> {
        self.records_from(Seq(0), usize::MAX)
    }
}

pub(crate) fn storage(err: impl std::fmt::Display) -> JournalError {
    JournalError::Storage(err.to_string())
}

pub(crate) fn input_hash(input: &Message) -> [u8; 32] {
    let mut val = serde_json::json!(input);
    val.sort_all_objects();
    Sha256::digest(val.to_string()).into()
}

pub(crate) fn outcome(records: &[Record], want: TurnId) -> Option<TurnOutcome> {
    records.iter().rev().find_map(|rec| match &rec.entry {
        Entry::TurnEnded { turn, outcome, .. } if *turn == want => Some(outcome.clone()),
        _ => None,
    })
}

pub(crate) fn receipt(records: &[Record], key: &RequestKey) -> Option<KeyReceipt> {
    records.iter().find_map(|rec| {
        let (k, input, turn) = rec.entry.admission()?;
        (k == key).then(|| KeyReceipt {
            key: key.clone(),
            seq: rec.seq,
            turn,
            input_hash: input_hash(input),
            ended: outcome(records, turn),
        })
    })
}

pub(crate) fn prepare(
    actual: Seq,
    plan: &CommitPlan,
    mut lookup: impl FnMut(&RequestKey) -> Result<Option<[u8; 32]>, JournalError>,
) -> Result<Vec<Record>, JournalError> {
    if actual != plan.expected_rev {
        return Err(JournalError::StaleRev {
            expected: plan.expected_rev,
            actual,
        });
    }

    let mut keys = std::collections::HashMap::new();
    let mut duplicates = 0;
    let mut admissions = 0;
    for (key, input, _) in plan.entries.iter().filter_map(Entry::admission) {
        admissions += 1;
        let hash = input_hash(input);
        if let Some(old) = keys.insert(key, hash) {
            if old != hash {
                return Err(JournalError::KeyConflict { key: key.clone() });
            }
            return Err(storage("repeated request key within commit"));
        }
        if let Some(old) = lookup(key)? {
            if old != hash {
                return Err(JournalError::KeyConflict { key: key.clone() });
            }
            duplicates += 1;
        }
    }

    if duplicates != 0 {
        let admission_only = plan.entries.iter().all(|entry| {
            entry.admission().is_some()
                || matches!(entry, Entry::TurnResumed { turn, .. } if plan.entries.iter().any(|start| {
                    matches!(start, Entry::TurnStarted { turn: t, key: Some(_), .. } if t == turn)
                }))
        });
        return if duplicates == admissions && admission_only {
            Ok(Vec::new())
        } else {
            Err(storage(
                "commit mixes duplicate admissions with new entries",
            ))
        };
    }

    let mut rev = actual.0;
    plan.entries
        .iter()
        .map(|entry| {
            rev = rev
                .checked_add(1)
                .ok_or_else(|| storage("sequence exhausted"))?;
            Ok(Record {
                seq: Seq(rev),
                entry: entry.clone(),
            })
        })
        .collect()
}
