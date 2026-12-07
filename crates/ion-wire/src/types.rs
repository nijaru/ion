use std::io::{self, Write};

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
}

impl Effort {
    pub fn label(self) -> &'static str {
        match self {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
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
    pub prefix_len: usize,
    pub stateful: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub model: ModelRef,
    pub system: Vec<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_output: u32,
    pub effort: Option<Effort>,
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

pub fn prefix_hash(req: &Request) -> [u8; 32] {
    hash_prefix(req, &req.messages)
}

pub fn prefix_hash_of(req: &Request, len: usize) -> Option<[u8; 32]> {
    Some(hash_prefix(req, req.messages.get(..len)?))
}

fn hash_prefix(req: &Request, messages: &[Message]) -> [u8; 32] {
    let mut hash = hash_params(req);
    for msg in messages {
        frame(&mut hash, json!(msg));
    }
    hash.finalize().into()
}

fn hash_params(req: &Request) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"ion-wire request prefix v1\0");
    frame(
        &mut hash,
        json!([req.model, req.system, req.tools, req.max_output, req.effort]),
    );
    if let Some(id) = &req.session_id {
        frame(&mut hash, json!({"session_id": id}));
    }
    hash
}

fn frame(hash: &mut Sha256, mut val: Value) {
    val.sort_all_objects();
    let mut len = ByteCounter(0);
    serde_json::to_writer(&mut len, &val)
        .unwrap_or_else(|err| unreachable!("JSON value could not be counted: {err}"));
    hash.update(len.0.to_be_bytes());
    serde_json::to_writer(HashWriter(hash), &val)
        .unwrap_or_else(|err| unreachable!("JSON value could not be hashed: {err}"));
}

struct ByteCounter(u64);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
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
            stateful: true,
        });
        assert_eq!(prefix_hash(&req), hash);
        req.max_output += 1;
        assert_ne!(prefix_hash(&req), hash);
    }
}
