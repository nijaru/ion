use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: ProviderId,
    pub model: ModelId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
}

impl Effort {
    /// Enabled levels, ordered from least to most reasoning.
    pub const ALL: &'static [Self] = &[
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageData {
    pub media_type: String,
    pub data_b64: String,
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
        Ok(Sha256::digest(serde_json::to_vec(&self.schema)?).into())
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::ReplayScope>,
    pub response_id: String,
    pub prefix_hash: [u8; 32],
    /// Number of messages already held by the server, including its reply.
    pub prefix_len: usize,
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

pub fn is_silent_overflow(resp: &Response, context_window: u64) -> bool {
    let Some(usage) = resp.usage.filter(|_| context_window > 0) else {
        return false;
    };
    let input = usage
        .input
        .max(usage.cache_read.saturating_add(usage.cache_write));
    match resp.stop {
        StopReason::EndTurn => input > context_window,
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
    #[error("rate limited: {msg}")]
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
    #[error("transport error: {0}")]
    Transport(String),
}

impl WireError {
    /// Whether the HTTP request returned 401 before a stream was opened.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized(_))
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimit { .. } | Self::TruncatedStream(_) | Self::Transport(_)
        )
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimit { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }
}

/// Incremental witness for a Responses request. Keep the digest state, not
/// another copy of the conversation, until the reply has been committed.
pub struct ResponsePrefix {
    scope: crate::ReplayScope,
    len: usize,
    hash: Sha256,
}

impl ResponsePrefix {
    pub fn begin(
        req: &mut Request,
        scope: crate::ReplayScope,
        previous: Option<Continuation>,
    ) -> Self {
        let mut hash = hash_params(req);
        let previous = previous.filter(|c| {
            !c.response_id.is_empty()
                && c.scope == Some(scope)
                && c.prefix_len <= req.messages.len()
        });
        let (prefix, suffix) = req
            .messages
            .split_at(previous.as_ref().map_or(0, |c| c.prefix_len));
        hash_messages(&mut hash, prefix);
        req.continuation =
            previous.filter(|c| <[u8; 32]>::from(hash.clone().finalize()) == c.prefix_hash);
        hash_messages(&mut hash, suffix);
        Self {
            scope,
            len: req.messages.len(),
            hash,
        }
    }

    pub fn finish(mut self, response_id: String, reply: &Message) -> Continuation {
        frame(&mut self.hash, json!(reply));
        Continuation {
            scope: Some(self.scope),
            response_id,
            prefix_hash: self.hash.finalize().into(),
            prefix_len: self.len + 1,
        }
    }
}

pub fn prefix_hash(req: &Request) -> [u8; 32] {
    hash_prefix(req, &req.messages)
}

pub fn prefix_hash_of(req: &Request, len: usize) -> Option<[u8; 32]> {
    Some(hash_prefix(req, req.messages.get(..len)?))
}

fn hash_prefix(req: &Request, messages: &[Message]) -> [u8; 32] {
    let mut hash = hash_params(req);
    hash_messages(&mut hash, messages);
    hash.finalize().into()
}

fn hash_messages(hash: &mut Sha256, messages: &[Message]) {
    for msg in messages {
        frame(hash, json!(msg));
    }
}

fn hash_params(req: &Request) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"ion-wire request prefix v1\0");
    frame(
        &mut hash,
        json!([req.model, req.system, req.tools, req.max_output, req.effort]),
    );
    if req.validated_tools {
        frame(&mut hash, json!({"validated_tools":true}));
    }
    if req.settings_history.is_some() {
        frame(&mut hash, json!({"settings_history":req.settings_history}));
    }
    if req.tool_history.is_some() {
        frame(&mut hash, json!({"tool_history":req.tool_history}));
    }
    if !req.inactive_tools.is_empty() {
        frame(&mut hash, json!({"inactive_tools": req.inactive_tools}));
    }
    if let Some(id) = &req.session_id {
        frame(&mut hash, json!({"session_id": id}));
    }
    hash
}

fn frame(hash: &mut Sha256, mut val: Value) {
    val.sort_all_objects();
    // Serialize once: the length prefix and the hashed bytes must agree,
    // and prefix hashing runs over the full conversation per request.
    let bytes = serde_json::to_vec(&val)
        .unwrap_or_else(|err| unreachable!("JSON value could not be serialized: {err}"));
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(&bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::tests::request;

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

    #[test]
    fn frame_preserves_length_prefixed_json() {
        let mut val = json!({"z": ["line\n", "🦀"], "a": {"b": -0.5, "a": null}});
        let mut got = Sha256::new();
        frame(&mut got, val.clone());

        val.sort_all_objects();
        let buf = val.to_string();
        let mut want = Sha256::new();
        want.update((buf.len() as u64).to_be_bytes());
        want.update(buf);
        assert_eq!(got.finalize(), want.finalize());
    }

    #[test]
    fn a_changed_reply_breaks_continuation_but_starts_a_new_prefix() {
        let scope = crate::ReplayScope::new("route", None);
        let mut req = request("openai");
        let reply = Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("original".into())],
        };
        let first = ResponsePrefix::begin(&mut req, scope, None).finish("one".into(), &reply);
        req.messages.push(Message {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("changed".into())],
        });
        let next = ResponsePrefix::begin(&mut req, scope, Some(first));
        assert!(req.continuation.is_none());
        let second = next.finish("two".into(), &reply);
        req.messages.push(reply);
        assert_eq!(second.prefix_hash, prefix_hash(&req));
    }

    #[test]
    fn canonical_prefix() {
        let mut req = request("openai");
        let mut tool = ToolSpec {
            name: "test".into(),
            description: String::new(),
            schema: json!({"properties":{"a":{},"b":{}},"type":"object"}),
        };
        req.tools.push(tool.clone());
        let hash = prefix_hash(&req);
        tool.schema = json!({"type":"object","properties":{"b":{},"a":{}}});
        req.tools[0] = tool;
        req.continuation = Some(Continuation {
            scope: None,
            response_id: "r".into(),
            prefix_hash: hash,
            prefix_len: req.messages.len(),
        });
        assert_eq!(prefix_hash(&req), hash);
        req.max_output += 1;
        assert_ne!(prefix_hash(&req), hash);
    }
}
