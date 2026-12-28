use std::{io, sync::Arc};

use ion_ai::WireError;
use ion_session::{JournalError, MachineError};

#[derive(Debug, Clone, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("committed history is unavailable at sequence {0}")]
    HistoryGap(u64),
    #[error(transparent)]
    Machine(#[from] MachineError),
    #[error(transparent)]
    Tool(#[from] ToolError),
    #[error(transparent)]
    Hook(#[from] HookError),
    #[error("turn {0:?} is paused after an interruption")]
    PassiveTurn(ion_session::TurnId),
    #[error("input cancelled before admission")]
    AdmissionCancelled,
    #[error("recovery cancelled; turn remains paused")]
    RecoveryCancelled,
    #[error("recovery already in progress")]
    RecoveryInProgress,
    #[error("session is compacting")]
    Compacting,
    #[error(transparent)]
    SavedChild(Box<SavedChildError>),
    #[error("Session changed while opening; reopen to use the current session")]
    SessionChanged,
    #[error("{primary}; cleanup: {cleanup}")]
    WithCleanup {
        #[source]
        primary: Box<RuntimeError>,
        cleanup: Box<RuntimeError>,
    },
    #[error("session is closed")]
    Closed,
    #[error("invalid runtime configuration: {0}")]
    InvalidConfig(String),
    #[error(transparent)]
    Io(Arc<io::Error>),
}

impl RuntimeError {
    /// Classify the original failure without losing joined cleanup diagnostics.
    pub fn primary(&self) -> &Self {
        match self {
            Self::WithCleanup { primary, .. } => primary.primary(),
            err => err,
        }
    }

    pub fn writer_fatal(&self) -> bool {
        matches!(
            self.primary(),
            Self::Journal(JournalError::CommitUncertain(_) | JournalError::Fenced)
        )
    }

    pub(crate) fn with_cleanup(primary: Option<Self>, cleanup: Self) -> Self {
        match primary {
            None => cleanup,
            Some(primary) => Self::WithCleanup {
                primary: Box::new(primary),
                cleanup: Box::new(cleanup),
            },
        }
    }
}

/// A failure after a delegated journal was opened and its origin verified.
/// The ID is always valid for inspection, not necessarily for retry.
#[derive(Debug, Clone, thiserror::Error)]
#[error("child {child_id}: {source}")]
pub struct SavedChildError {
    pub child_id: String,
    pub journal: std::path::PathBuf,
    #[source]
    pub source: RuntimeError,
    /// Absent when close itself failed. Never synthesize a clean report.
    pub close: Option<crate::CloseReport>,
}

impl SavedChildError {
    /// True when the caller cannot rely on settlement, even if a report exists.
    pub fn uncertain(&self) -> bool {
        self.close
            .as_ref()
            .is_none_or(|report| !report.cleanup_errors.is_empty())
            || matches!(
                self.source,
                RuntimeError::WithCleanup { .. }
                    | RuntimeError::Tool(ToolError::Cleanup(_) | ToolError::Unknown(_))
                    | RuntimeError::Journal(
                        JournalError::CommitUncertain(_) | JournalError::Fenced
                    )
            )
    }
}

impl From<io::Error> for RuntimeError {
    fn from(err: io::Error) -> Self {
        Self::Io(Arc::new(err))
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ToolError {
    /// A failed call may already have published effects. Preserve them
    /// without weakening the underlying error's settlement requirements.
    #[error("{source}")]
    Observed {
        source: Box<ToolError>,
        evidence: ion_session::ToolEvidence,
    },
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    Unknown(String),
    #[error("{0}")]
    InvalidArgs(String),
    #[error("{0}")]
    Denied(String),
    #[error("tool cancelled")]
    Cancelled,
    #[error("tool cleanup failed: {0}")]
    Cleanup(String),
}

impl From<io::Error> for ToolError {
    fn from(err: io::Error) -> Self {
        Self::Failed(err.to_string())
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct HookError(pub String);
