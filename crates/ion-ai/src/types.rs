use crate::Continuation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: ProviderId,
    pub model: ModelId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    Responses,
    #[serde(rename = "codex")]
    CodexResponses,
    Anthropic,
    Gemini,
    #[serde(rename = "chat")]
    ChatCompletions,
}

/// Provider proof for a readable checkpoint. The text remains portable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummarySignature {
    pub source: ReplaySource,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedSummary {
    pub content: String,
    pub proof: SummarySignature,
}

impl SignedSummary {
    pub const PREFIX: &'static str = "Summary of earlier conversation:\n";
}

/// A replacement window is indivisible. Preserve even item types the
/// ordinary response decoder doesn't understand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesWindow {
    pub source: ReplaySource,
    pub envelope: [u8; 32],
    pub output: std::sync::Arc<[Value]>,
}

impl ResponsesWindow {
    pub fn bytes(&self) -> usize {
        crate::json_len(&self.output).unwrap_or(usize::MAX)
    }

    pub fn valid(&self) -> bool {
        self.source.api == Some(WireFormat::Responses)
            && self.source.scope.is_some()
            && self.output.iter().all(Value::is_object)
            && self.output.iter().any(|item| item["type"] == "compaction")
            && self
                .output
                .iter()
                .filter(|item| item["type"] == "compaction")
                .all(|item| {
                    item["encrypted_content"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeSummary {
    Signed(SignedSummary),
    Window(ResponsesWindow),
}

impl NativeSummary {
    pub fn source(&self) -> &ReplaySource {
        match self {
            Self::Signed(s) => &s.proof.source,
            Self::Window(w) => &w.source,
        }
    }
}

/// Private journal payload. Untagged to read the original signature records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CheckpointProof {
    Signed(SummarySignature),
    Window(ResponsesWindow),
}

/// The requested route that produced model-private replay material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::ReplayScope>,
    pub model: ModelRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WireFormat>,
}

impl ReplaySource {
    fn matches(&self, model: &ModelRef, api: Option<WireFormat>) -> bool {
        self.model == *model
            && self.api.is_some()
            && self.api == api
            && !model.provider.0.is_empty()
            && !model.model.0.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Minimal,
    Off,
    Max,
}

impl Effort {
    /// Enabled levels, ordered from least to most reasoning.
    pub const ALL: &'static [Self] = &[
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    pub const STANDARD: &'static [Self] = &[
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
    ];

    pub fn levels() -> impl Iterator<Item = Self> + Clone {
        std::iter::once(Self::Off).chain(Self::ALL.iter().copied())
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// The explicit reasoning choices for one model. An omitted effort is not Off.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffortSet(u8);

impl FromIterator<Effort> for EffortSet {
    fn from_iter<T: IntoIterator<Item = Effort>>(values: T) -> Self {
        Self(values.into_iter().fold(0, |bits, e| bits | (1 << e as u8)))
    }
}

impl EffortSet {
    pub fn contains(self, level: Effort) -> bool {
        self.0 & (1 << level as u8) != 0
    }

    pub fn levels(self) -> impl Iterator<Item = Effort> + Clone {
        Effort::levels().filter(move |&e| self.contains(e))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageData {
    pub media_type: String,
    pub data_b64: String,
}

impl ImageData {
    /// Total decoded image budget per user prompt, before base64 expansion.
    pub const PROMPT_BYTES: usize = 2 * 1024 * 1024;
    pub const PNG: &str = "image/png";
    pub const JPEG: &str = "image/jpeg";
    pub const GIF: &str = "image/gif";
    pub const WEBP: &str = "image/webp";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpaqueSig {
    pub provider: ProviderId,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponsesStatus {
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::ReplayScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WireFormat>,
    pub id: String,
    pub status: ResponsesStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::ReplayScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WireFormat>,
    pub id: String,
    pub status: ResponsesStatus,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentPart {
    Text(String),
    ResponsesText {
        text: String,
        refusal: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<ResponsesMessage>,
    },
    Image(ImageData),
    Reasoning {
        text: String,
        sig: Option<OpaqueSig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<ReplaySource>,
    },
    ToolCall {
        id: String,
        name: String,
        args: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<ResponsesCall>,
    },
    ToolResult {
        call_id: String,
        name: String,
        text: String,
        images: Vec<ImageData>,
        is_error: bool,
    },
}

impl ContentPart {
    // Codecs know the logical API; transports additionally verify ReplaySource::accepts.
    pub(crate) fn replay_matches(&self, model: &ModelRef, api: Option<WireFormat>) -> bool {
        match self {
            Self::Reasoning { source, sig, .. } => {
                source.as_ref().is_some_and(|src| src.matches(model, api))
                    && sig
                        .as_ref()
                        .is_none_or(|sig| sig.provider == model.provider)
            }
            Self::ResponsesText {
                replay: Some(meta), ..
            } => meta.model.as_ref() == Some(model) && meta.api.is_some() && meta.api == api,
            Self::ToolCall {
                replay: Some(meta), ..
            } => meta.model.as_ref() == Some(model) && meta.api.is_some() && meta.api == api,
            _ => true,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(s) | Self::ResponsesText { text: s, .. } => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<ContentPart>,
}

impl Message {
    /// User input cannot carry provider replay metadata or fabricate tool traffic.
    pub fn is_user_input(&self) -> bool {
        self.role == Role::User
            && self
                .parts
                .iter()
                .all(|part| matches!(part, ContentPart::Text(_) | ContentPart::Image(_)))
    }

    /// Visible text in order, without reasoning, tool payloads or synthetic separators.
    pub fn text(&self) -> String {
        self.parts.iter().filter_map(ContentPart::text).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

impl ToolSpec {
    /// The catalog sorts schema keys before publishing or fingerprinting a declaration.
    pub fn schema_hash(&self) -> serde_json::Result<[u8; 32]> {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &self.schema)?;
        Ok(hash.finalize().into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    ContentFilter,
    Other(String),
}

/// Provider token counts where `input` is total prompt tokens (including `cache_read` and `cache_write`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPeriod {
    /// Number of projected assistant messages through the end of this period.
    pub through: usize,
    pub disabled: Vec<String>,
    /// Rewind from the next period without repeating unchanged schemas.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous: Vec<ToolSpec>,
}

/// Previous settings through each projected assistant ordinal. The request
/// itself holds the current settings, so an effort change needn't copy the prompt.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsHistory {
    pub systems: Vec<(usize, Vec<String>)>,
    pub efforts: Vec<(usize, Option<Effort>)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetention {
    None,
    #[default]
    Short,
    Long,
}

impl CacheRetention {
    fn is_default(&self) -> bool {
        *self == Self::Short
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub model: ModelRef,
    pub system: Vec<String>,
    pub messages: Vec<Message>,
    /// Callable tools only. Non-native codecs must never advertise inactive declarations.
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inactive_tools: Vec<ToolSpec>,
    /// Keep Gemini in validated mode even when every declaration is active.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub validated_tools: bool,
    /// Some from the first request on routes with inline tool changes, even
    /// before the first change, so the transport can stabilize its prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_history: Option<Vec<ToolPeriod>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_history: Option<SettingsHistory>,
    pub max_output: u32,
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "CacheRetention::is_default")]
    pub cache_retention: CacheRetention,
    /// Explicit per-request permission, never inherited from a saved ID.
    #[serde(skip)]
    pub store_responses: bool,
    pub continuation: Option<Continuation>,
    /// Native replacement for the summary at the start of the portable history.
    #[serde(skip)]
    pub native_summary: Option<NativeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub parts: Vec<ContentPart>,
    pub stop: StopReason,
    pub usage: Option<Usage>,
    pub response_id: Option<String>,
}

impl Response {
    /// Some providers can emit tool blocks even with a normal stop reason.
    pub fn has_tool_calls(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, ContentPart::ToolCall { .. }))
    }
}

pub fn is_silent_overflow(resp: &Response, context_window: u64) -> bool {
    let Some(usage) = resp.usage.filter(|_| context_window > 0) else {
        return false;
    };
    let input = usage
        .input
        .max(usage.cache_read.saturating_add(usage.cache_write));
    match resp.stop {
        // Usage is an estimate for the next request, not a reason to discard
        // a completed answer and repeat inference against a different input.
        StopReason::EndTurn => {
            input > context_window
                && (resp.has_tool_calls()
                    || resp
                        .parts
                        .iter()
                        .filter_map(ContentPart::text)
                        .all(|s| s.trim().is_empty()))
        }
        StopReason::MaxTokens => usage.output == 0 && input >= context_window,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallDelta {
        id: String,
        name: Option<String>,
        args_delta: String,
    },
    Done(Response),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("authentication failed: {0}")]
    Unauthorized(String),
    #[error("rate limited{}: {msg}", retry_hint(*.retry_after_ms))]
    RateLimit {
        retry_after_ms: Option<u64>,
        msg: String,
    },
    #[error("context overflow: {0}")]
    ContextOverflow(String),
    #[error("unsupported image input: {0}")]
    UnsupportedImage(String),
    #[error("previous response not found: {0}")]
    PreviousResponseNotFound(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("truncated stream: {0}")]
    TruncatedStream(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("codec error: {0}")]
    Codec(String),
    #[error("{0} refused the connection.")]
    ConnectionRefused(String),
    /// The provider may already have accepted the POST. Do not resend it.
    #[error("{0} (request may have been accepted)")]
    RequestTimeout(String),
    #[error("transport error: {0}")]
    Transport(String),
}

/// Fallback delay for a zero-based retry without a provider hint. Callers
/// choose jitter and enforce their own retry budgets.
pub fn retry_backoff(base: Duration, retry: u32, jitter_percent: u8) -> Duration {
    let cap = Duration::from_secs(8);
    let delay = base.saturating_mul(1 << retry.min(4)).min(cap);
    (delay + delay * u32::from(jitter_percent) / 100).min(cap)
}

fn retry_hint(ms: Option<u64>) -> String {
    match ms {
        None | Some(0) => String::new(),
        Some(ms) => format!(" (retry after {}s)", ms.div_ceil(1000)),
    }
}

/// Safe to publish without including a provider message or endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryReason {
    /// Includes overload and transient errors carrying a provider retry delay.
    ProviderBackoff,
    TruncatedStream,
    Transport,
    ConnectionRefused,
}

impl WireError {
    /// Whether the HTTP request returned 401 before a stream was opened.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized(_))
    }

    pub fn is_retryable(&self) -> bool {
        self.retry_reason().is_some()
    }

    pub fn retry_reason(&self) -> Option<RetryReason> {
        Some(match self {
            Self::RateLimit { .. } => RetryReason::ProviderBackoff,
            Self::TruncatedStream(_) => RetryReason::TruncatedStream,
            Self::Transport(_) => RetryReason::Transport,
            Self::ConnectionRefused(_) => RetryReason::ConnectionRefused,
            _ => return None,
        })
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimit { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_bounds_the_exponent_and_jitter() {
        let base = Duration::from_millis(500);
        assert_eq!(retry_backoff(base, 0, 0), base);
        assert_eq!(retry_backoff(base, 1, 20), Duration::from_millis(1200));
        assert_eq!(retry_backoff(base, 4, 20), Duration::from_secs(8));
        assert_eq!(
            retry_backoff(Duration::MAX, u32::MAX, 20),
            Duration::from_secs(8)
        );
        assert_eq!(
            retry_backoff(Duration::from_millis(1), 5, 0),
            Duration::from_millis(16)
        );
    }

    #[test]
    fn detects_silent_overflow_with_cache_reads_and_stop_specific_boundaries() {
        let mut resp = Response {
            parts: vec![],
            stop: StopReason::EndTurn,
            usage: Some(Usage {
                input: 100,
                cache_read: 80,
                ..Usage::default()
            }),
            response_id: None,
        };
        assert!(!is_silent_overflow(&resp, 0));
        assert!(!is_silent_overflow(&resp, 100));
        assert!(is_silent_overflow(&resp, 99));
        resp.parts.push(ContentPart::Text("answer".into()));
        assert!(!is_silent_overflow(&resp, 99));
        resp.parts.push(ContentPart::ToolCall {
            id: "1".into(),
            name: "edit".into(),
            args: serde_json::json!({}),
            replay: None,
        });
        assert!(is_silent_overflow(&resp, 99));
        resp.parts.clear();
        resp.stop = StopReason::MaxTokens;
        assert!(is_silent_overflow(&resp, 100));
        assert!(!is_silent_overflow(&resp, 101));
        resp.usage.as_mut().unwrap().output = 1;
        assert!(!is_silent_overflow(&resp, 100));
        resp.stop = StopReason::ToolUse;
        assert!(!is_silent_overflow(&resp, 99));
        resp.stop = StopReason::EndTurn;
        resp.usage.as_mut().unwrap().input = u64::MAX;
        assert!(!is_silent_overflow(&resp, u64::MAX));
        assert!(is_silent_overflow(&resp, u64::MAX - 1));
        resp.usage = None;
        assert!(!is_silent_overflow(&resp, 100));
    }
}
