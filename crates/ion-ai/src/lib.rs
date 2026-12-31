//! Provider-independent messages, inference clients and streaming model adapters.

#[cfg(feature = "http")]
mod provider;
#[cfg(feature = "http")]
pub use provider::{
    CompactFuture, EventStream, HttpProvider, ModelProvider, ScriptedProvider, StreamFuture,
};

pub mod codec;
mod context;
mod continuation;
pub use context::{ContextChange, ModelContext};
pub use continuation::{Continuation, ResponsePrefix, prefix_hash, prefix_hash_of};
#[cfg(feature = "http")]
pub mod http;
mod json;
pub use json::{json_len, json_prefix, validate_tool_args};
mod quota;
pub use quota::{QuotaFeed, QuotaSource, QuotaWindow};
mod replay;
mod sse;
mod types;
pub use replay::ReplayScope;

pub use sse::{SseDecoder, SseEvent};
pub use types::{
    CacheRetention, CheckpointProof, ContentPart, Effort, EffortSet, ImageData, Message, ModelId,
    ModelRef, NativeSummary, OpaqueSig, ProviderId, ReplaySource, Request, Response, ResponsesCall,
    ResponsesMessage, ResponsesStatus, ResponsesWindow, RetryReason, Role, SettingsHistory,
    SignedSummary, StopReason, StreamEvent, SummarySignature, ToolPeriod, ToolSpec, Usage,
    WireError, WireFormat, is_silent_overflow, retry_backoff,
};
