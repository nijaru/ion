//! Tokio session driver and embeddable Rust SDK.

mod actor;
mod clock;
mod compact_tool;
mod error;
mod hook;
mod observer;
pub mod policy;
mod profile;
mod provider;
mod session;
mod tool;

pub(crate) use actor::EffectTracker;
pub use actor::{
    Admission, Agent, CloseMode, CloseReport, Feed, Input, InterruptReport, Outcome, ReceiptStatus,
    TurnSummary,
};
pub use clock::SystemClock;
pub use compact_tool::CompactTool;
pub use error::{HookError, RuntimeError, ToolError};
pub use hook::{Approval, Hook, HookDecision, HookFuture, HookPipeline, PostToolCall, PreToolCall};
pub use ion_core::{
    ArtifactId, ArtifactRef, Authority, Clock, ContextConfig, Entry, InstantMs, JournalError,
    KeyReceipt, LiveTail, MachineError, OccurrenceId, PromptOrigin, Record, RecoveryProof,
    ReplayPolicy, RequestKey, Seq, SessionId, SqliteHistory, ToolStatus, TurnId, TurnOutcome,
    WallMs,
};
pub use ion_wire::http::{Endpoint, HttpClient, HttpTimeouts, WireFormat};
pub use ion_wire::{
    ContentPart, Continuation, Effort, ImageData, Message, ModelId, ModelRef, OpaqueSig,
    ProviderId, ReplaySource, Request, Response, Role, StopReason, StreamEvent, ToolSpec, Usage,
    WireError,
};
pub use observer::{Notice, Observer};
pub use policy::{HostPermissions, Policy};
pub use profile::{CompactionPolicy, RetryPolicy, RuntimeBuilder, RuntimeProfile};
pub use provider::{EventStream, HttpProvider, ModelProvider, ScriptedProvider, StreamFuture};
pub use session::{
    CompactOutcome, Compaction, RestoreTools, RestoredTools, Runtime, Session, SessionSettings,
    SessionStatus, ToolUpdate,
};
pub use tokio_util::sync::CancellationToken;
pub use tool::{
    CatalogHandle, ChildOutcome, ChildSession, TOOL_IMAGE_BYTES, Tool, ToolCapture, ToolCatalog,
    ToolContext, ToolFuture, ToolOutput, TypedTool, capture_limit, fn_tool, spawn_blocking,
};
