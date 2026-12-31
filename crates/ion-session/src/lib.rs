//! The sans-I/O turn machine, journal, context projection, and transcript.

pub mod clock;
pub mod context;
mod evidence;
mod facts;
pub use evidence::{CommandReceipt, ToolEvidence};
pub use facts::{ReportInfo, ToolFacts};
pub mod ids;
pub mod journal;
pub mod machine;
mod mail;
pub use mail::{Mail, MailKind};
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod transcript;

pub use clock::{Clock, FakeClock, InstantMs, WallMs};
pub use context::{
    CompactionPlan, ContextConfig, ContextUsage, ProjectedContext, batch_allowance,
    estimate_context_tokens, estimate_request_bytes, plan_compaction, prepare_compaction_prefix,
    project_messages, project_pruned, project_with_envelope, select_compaction_cut,
};
pub use ids::{
    ArtifactId, ArtifactRef, AttemptId, DelegationOrigin, OccurrenceId, RequestKey, Seq, SessionId,
    TurnId,
};
pub use journal::{
    ActiveTurnSummary, AgentBinding, AgentErrorKind, AgentExecution, AgentUpdate, CheckpointFiles,
    CommitOutcome, CommitPlan, CompactRequest, Entry, ExecutionNote, Journal, JournalError,
    JournalHead, KeyReceipt, MemJournal, OperatorCall, PendingIntent, PromptOrigin, QueuedCall,
    Record, ReplayPolicy, Scratchpad, ToolStatus, TurnOutcome, UserPrompt, fold_head,
    validate_tool_batch,
};
pub use machine::{
    AppliedStep, Authority, Committed, Destinations, DispatchedCall, Effect, Event, ExecutionId,
    MachineError, RejectedCall, Step, ToolFingerprint, TurnMachine,
};
#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteHistory, SqliteJournal};
pub use transcript::{ActiveTool, Item, ItemId, ItemKind, LiveTail, Transcript};
