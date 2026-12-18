//! Tokio session driver and embeddable Rust SDK.

mod actor;
mod clock;
mod compact_tool;
mod error;
mod hook;
mod observer;
pub mod policy;
mod profile;
mod session;
mod tool;
pub use actor::CommandIo;

pub use actor::{Agent, Feed, Input, Outcome};
pub use clock::SystemClock;
pub use compact_tool::CompactTool;
pub use error::{HookError, RuntimeError, ToolError};
pub use hook::{Approval, Hook, HookDecision, HookFuture, HookPipeline, PostToolCall, PreToolCall};
pub use ion_ai::http::{Endpoint, HttpClient, HttpTimeouts, WireFormat};
pub use ion_ai::{
    CompactFuture, EventStream, HttpProvider, ModelProvider, ScriptedProvider, StreamFuture,
};
pub use ion_ai::{
    ContentPart, Continuation, Effort, ImageData, Message, ModelId, ModelRef, NativeSummary,
    OpaqueSig, ProviderId, ReplaySource, Request, Response, ResponsesWindow, Role, SignedSummary,
    StopReason, StreamEvent, SummarySignature, ToolSpec, Usage, WireError,
};
pub use ion_session::{
    ArtifactId, ArtifactRef, Authority, Clock, ContextConfig, Entry, InstantMs, JournalError,
    KeyReceipt, LiveTail, MachineError, OccurrenceId, PromptOrigin, Record, RecoveryProof,
    ReplayPolicy, RequestKey, Seq, SessionId, SqliteHistory, ToolStatus, TurnId, TurnOutcome,
    WallMs,
};
pub use observer::{Notice, Observer};
pub use policy::{HostPermissions, Policy};
pub use profile::{CompactionPolicy, RetryPolicy, RuntimeBuilder, RuntimeProfile};
pub use session::{
    Admission, CloseMode, CloseReport, CompactOutcome, Compaction, FollowUp, InterruptReport,
    ReceiptStatus, RestoreTools, RestoredTools, Run, Runtime, Session, SessionSettings,
    SessionStatus, ToolUpdate, TurnSummary,
};
pub use tokio_util::sync::CancellationToken;
pub use tool::{
    CatalogHandle, ChildOutcome, ChildSession, ResolvedModel, TOOL_IMAGE_BYTES, Tool, ToolCapture,
    ToolCatalog, ToolContext, ToolFuture, ToolOutcome, ToolOutput, TypedTool, capture_limit,
    fn_tool, spawn_blocking,
};
