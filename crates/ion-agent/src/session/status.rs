use ion_ai::{Effort, ModelRef, Usage};
use ion_session::{KeyReceipt, LiveTail, RecoveryProof, Seq, SessionId, TurnId, TurnOutcome};
use std::{path::PathBuf, sync::Arc};
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub rev: Seq,
    pub compacting: bool,
    pub live: Arc<LiveTail>,
    pub model: Option<ModelRef>,
    pub effort: Option<Effort>,
    pub name: Option<String>,
    active: Option<Active>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Active {
    turn: TurnId,
    generation: u64,
    operator: bool,
    lost_custody: Option<SessionId>,
}

impl SessionStatus {
    pub(crate) fn from_head(
        head: ion_session::JournalHead,
        working: bool,
        compacting: bool,
        live: Arc<LiveTail>,
    ) -> Self {
        Self {
            rev: head.rev,
            compacting,
            live,
            model: None,
            effort: None,
            name: None,
            active: head.active.map(|a| Active {
                turn: a.turn,
                generation: a.generation,
                operator: a.is_operator(),
                lost_custody: (!working).then_some(head.session),
            }),
        }
    }

    pub fn active_turn(&self) -> Option<TurnId> {
        self.active.as_ref().map(|a| a.turn)
    }

    pub fn running_turn(&self) -> Option<TurnId> {
        self.active_turn().filter(|_| !self.passive())
    }

    pub fn generation(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.generation)
    }

    pub fn operator(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.operator)
    }

    pub fn passive(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.lost_custody.is_some())
    }

    /// Bound to this snapshot. Resume rechecks the session, turn and generation.
    pub fn recovery(&self) -> Option<RecoveryProof> {
        let a = self.active.as_ref()?;
        Some(RecoveryProof::CustodyLost {
            session_id: a.lost_custody.clone()?,
            turn: a.turn,
            generation: a.generation,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SessionSettings {
    pub model: ModelRef,
    pub model_available: bool,
    pub compaction_model: Option<ModelRef>,
    pub compaction_available: bool,
    pub effort: Option<Effort>,
    pub cwd: PathBuf,
    pub context_window: Option<u64>,
    pub context_tokens: Option<u64>,
    pub auto_compact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactOutcome {
    Compacted,
    LocalFallback,
    NothingToCompact,
    Cancelled,
}

/// Lifecycle of a duplicate keyed admission's original turn, resolved at
/// the actor boundary: a retrying caller learns whether to wait, recover
/// explicitly, or read the settled outcome without dispatching anything.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Active,
    PassiveNeedsRecovery,
    Settled(TurnOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Started(super::Run),
    Steered(TurnId),
    Existing {
        receipt: KeyReceipt,
        status: ReceiptStatus,
    },
}

impl Admission {
    pub(crate) fn into_run(self) -> Result<super::Run, crate::RuntimeError> {
        match self {
            Self::Started(run) => Ok(run),
            _ => Err(ion_session::MachineError::InvalidEvent("expected a fresh run".into()).into()),
        }
    }

    pub fn turn(&self) -> TurnId {
        match self {
            Self::Started(run) => run.turn(),
            Self::Steered(turn) => *turn,
            Self::Existing { receipt, .. } => receipt.turn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub turn: TurnId,
    pub rev: Seq,
    pub outcome: TurnOutcome,
    pub text: String,
    pub usage: Usage,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CloseMode {
    #[default]
    Drain,
    StopAndJoin,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloseReport {
    pub cleanup_errors: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InterruptReport {
    pub cleanup_errors: Vec<String>,
}
