use ion_ai::{Effort, ModelRef};
use ion_session::{ExecutionId, KeyReceipt, LiveTail, Seq, TurnId, TurnOutcome};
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
    id: ExecutionId,
    operator: bool,
    stopping: bool,
    working: bool,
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
            active: ExecutionId::current(&head).map(|id| Active {
                id,
                working,
                operator: head.active.as_ref().is_some_and(|a| a.is_operator()),
                stopping: head.active.as_ref().is_some_and(|a| a.stopping),
            }),
        }
    }

    pub fn active_turn(&self) -> Option<TurnId> {
        self.active.as_ref().map(|a| a.id.turn)
    }

    pub fn running_turn(&self) -> Option<TurnId> {
        self.active_turn().filter(|_| !self.passive())
    }

    /// A running turn committed to stopping but still joining its work.
    /// A paused journal instead needs recovery, even if it recorded a stop.
    pub fn stopping_turn(&self) -> Option<TurnId> {
        self.active
            .as_ref()
            .filter(|a| a.working && a.stopping)
            .map(|a| a.id.turn)
    }

    pub fn generation(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.id.generation)
    }

    pub fn operator(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.operator)
    }

    pub fn passive(&self) -> bool {
        self.active.as_ref().is_some_and(|a| !a.working)
    }

    /// Bound to this snapshot. Resume rechecks the session, turn and generation.
    pub fn recovery(&self) -> Option<ExecutionId> {
        self.active
            .as_ref()
            .filter(|a| !a.working)
            .map(|a| a.id.clone())
    }
}

#[derive(Debug, Clone)]
pub struct SessionSettings {
    pub quota: Option<ion_ai::QuotaFeed>,
    pub model: ModelRef,
    pub model_available: bool,
    /// Stable identity of the executing peer, independent of the current catalog.
    pub peer_id: Option<String>,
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

pub use crate::turn::lifecycle::TurnSummary;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CloseMode {
    #[default]
    Drain,
    StopAndJoin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandDisposition {
    Exited,
    Failed,
    InterruptedOnClose,
    PreviouslyStopped,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSettlement {
    pub id: uuid::Uuid,
    pub model_launched: bool,
    pub disposition: CommandDisposition,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloseReport {
    pub commands: Vec<CommandSettlement>,
    pub cleanup_errors: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InterruptReport {
    pub cleanup_errors: Vec<String>,
}
