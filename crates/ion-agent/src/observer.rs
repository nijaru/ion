use ion_session::{LiveTail, Record, Seq, TurnId, TurnOutcome};
use std::sync::Arc;
use tokio::sync::broadcast::{Receiver, error::RecvError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Committed(Record),
    Live {
        rev: Seq,
        turn: Option<TurnId>,
        tail: Arc<LiveTail>,
    },
    Compacting(bool),
    /// Automatic summarization failed and no local checkpoint could be saved.
    /// Nonfatal: the driver may still recover by pruning the request.
    CompactionFailed(String),
    ContextTokens(u64),
    /// Transient timing of a successful provider stream, excluding retry waits.
    /// Output counts come only from the subsequent assistant commit.
    StreamTiming {
        turn: TurnId,
        first: std::time::Duration,
        generation: std::time::Duration,
    },
    TurnSettled {
        turn: TurnId,
        outcome: TurnOutcome,
        /// Next physical turn admitted in the same commit, if work continues.
        continuation: Option<TurnId>,
        /// Committed revision at settlement: the resync cut a lagging
        /// observer catches up to via `Status` + `Entries`.
        rev: Seq,
    },
    Lagged {
        dropped: u64,
    },
}

pub struct Observer(pub(crate) Receiver<Notice>);

impl Observer {
    pub async fn recv(&mut self) -> Option<Notice> {
        match self.0.recv().await {
            Ok(notice) => Some(notice),
            Err(RecvError::Lagged(dropped)) => Some(Notice::Lagged { dropped }),
            Err(RecvError::Closed) => None,
        }
    }
}
