use super::{Cursor, Entry, Record};

impl Cursor {
    pub(super) fn record(&mut self, rec: &Record) {
        if rec.seq <= self.rev {
            return;
        }
        use Entry::*;
        self.turn = match rec.entry {
            TurnStarted { turn, .. }
            | TurnResumed { turn, .. }
            | SteerAdmitted { turn, .. }
            | AssistantCommitted { turn, .. }
            | ModelAborted { turn, .. }
            | ChildToolIntent { turn, .. }
            | ChildToolObserved { turn, .. }
            | AuthorityUpdated { turn, .. }
            | ToolIntent { turn, .. }
            | ToolResult { turn, .. }
            | TurnStopRequested { turn, .. } => Some(turn),
            TurnEnded { .. } => None,
            Compaction { .. } => self.turn,
        };
        self.rev = rec.seq;
    }
}
