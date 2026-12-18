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
    #[error("{primary}; child cleanup also failed: {cleanup}")]
    ChildCleanup {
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

impl From<io::Error> for RuntimeError {
    fn from(err: io::Error) -> Self {
        Self::Io(Arc::new(err))
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ToolError {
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
