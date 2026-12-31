//! Portable turn decisions and the native Tokio session driver.

pub mod turn;
pub use turn::{PreToolCall, RetryPolicy, TOOL_IMAGE_BYTES, ToolOrigin};

#[cfg(feature = "native")]
mod actor;
#[cfg(feature = "native")]
mod backend;
#[cfg(feature = "native")]
mod clock;
#[cfg(feature = "native")]
mod compact_tool;
#[cfg(feature = "native")]
mod error;
#[cfg(feature = "native")]
mod hook;
#[cfg(feature = "native")]
mod observer;
#[cfg(feature = "native")]
pub mod policy;
#[cfg(feature = "native")]
pub mod process;
#[cfg(feature = "native")]
mod profile;
#[cfg(feature = "native")]
mod session;
#[cfg(feature = "native")]
mod tool;

#[cfg(feature = "native")]
pub use native::*;

#[cfg(feature = "native")]
mod native {
    pub use crate::actor::{
        AgentGroup, CommandIo, CommandState, Decision, DecisionInbox, Delegation, Human,
        HumanRequest, ManagedCommand, MessageReceipt, Peer, ReplyWait, RequestKind,
    };
    pub use ion_session::{MailKind, ToolFacts};

    pub use crate::actor::{Feed, Replay};
    pub use crate::backend::*;
    pub use crate::clock::SystemClock;
    pub use crate::compact_tool::CompactTool;
    pub use crate::error::{HookError, RuntimeError, SavedChildError, ToolError};
    pub use crate::hook::{
        Approval, ApprovalRequest, Hook, HookDecision, HookFuture, HookPipeline, PostToolCall,
    };
    pub use crate::observer::{Notice, Observer};
    pub use crate::policy::{HostPermissions, Policy};
    pub use crate::profile::{CompactionPolicy, RuntimeBuilder, RuntimeProfile};
    pub use crate::session::{
        Admission, CloseMode, CloseReport, CommandDisposition, CommandSettlement, CompactOutcome,
        Compaction, FollowUp, InterruptReport, ReceiptStatus, RestoreTools, RestoredTools, Run,
        Runtime, Session, SessionClient, SessionSettings, SessionStatus, SteeringDraft, ToolUpdate,
        TurnSummary,
    };
    pub use crate::tool::{
        CatalogHandle, ChildBinding, ChildCompletion, ChildOutcome, ChildSession, ResolvedModel,
        SubagentModelInfo, SubagentRoutes, Tool, ToolCapture, ToolCatalog, ToolContext, ToolFuture,
        ToolOutcome, ToolOutput, ToolSurface, TypedTool, capture_limit, fn_tool, spawn_blocking,
    };
    pub use ion_ai::http::{Endpoint, HttpClient, HttpTimeouts, WireFormat};
    pub use ion_ai::{
        CompactFuture, EventStream, HttpProvider, ModelProvider, ScriptedProvider, StreamFuture,
    };
    pub use ion_ai::{
        ContentPart, Continuation, Effort, ImageData, Message, ModelId, ModelRef, NativeSummary,
        OpaqueSig, ProviderId, ReplaySource, Request, Response, ResponsesWindow, Role,
        SignedSummary, StopReason, StreamEvent, SummarySignature, ToolSpec, Usage, WireError,
    };
    pub use ion_session::{
        ArtifactId, ArtifactRef, Authority, Clock, ContextConfig, Entry, ExecutionId, InstantMs,
        JournalError, KeyReceipt, LiveTail, MachineError, OccurrenceId, PromptOrigin, Record,
        ReplayPolicy, RequestKey, Seq, SessionId, SqliteHistory, ToolStatus, TurnId, TurnOutcome,
        UserPrompt, WallMs,
    };
    pub use tokio_util::sync::CancellationToken;
}
