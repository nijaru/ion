// All providers latch the first failure or terminal response. Subsequent
// packets can neither repair a malformed call nor publish a second response.
macro_rules! decoder_frames {
    () => {
        pub fn feed(&mut self, ev: &SseEvent) -> Result<Vec<StreamEvent>, WireError> {
            self.frame(ev).map(Frame::events)
        }

        pub(crate) fn frame(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
            if let Some(out) = self.terminal.replay() {
                return out;
            }
            let out = self.decode(ev);
            self.terminal.record(&out);
            out
        }
    };
}

pub mod anthropic;
mod budget;
pub mod chat;
pub(crate) mod failure;
pub mod gemini;
mod ids;
mod overflow;
pub use overflow::image_unsupported;
pub(crate) use overflow::{context_overflow, throttled};
#[cfg(test)]
mod limits;
#[cfg(test)]
mod replay_tests;
pub mod responses;

use std::collections::HashSet;

use serde_json::Value;

use budget::{Budget, serialized_len};
use failure::provider_error;

use crate::{
    ContentPart, Effort, ImageData, ModelRef, Response, Role, SseEvent, StreamEvent, WireError,
    WireFormat,
};

/// Rebase inclusive end ordinals to the boundaries where settings take effect.
/// The first value is the request baseline, the last is the current setting.
fn periods<'a, T>(
    past: &'a [(usize, T)],
    current: &'a T,
) -> Result<impl Iterator<Item = (usize, &'a T)>, WireError> {
    if past.first().is_some_and(|p| p.0 == 0) || past.windows(2).any(|w| w[0].0 >= w[1].0) {
        return Err(WireError::InvalidRequest(
            "unordered settings history".into(),
        ));
    }
    let starts = std::iter::once(0).chain(past.iter().map(|(end, _)| *end));
    let values = past.iter().map(|(_, value)| value).chain([current]);
    Ok(starts.zip(values))
}

impl crate::ToolPeriod {
    fn rewind<'a>(
        &'a self,
        specs: &mut std::collections::BTreeMap<&'a str, &'a crate::ToolSpec>,
        end: usize,
    ) -> Result<(), WireError> {
        let invalid = || WireError::InvalidRequest("invalid inline tool history".into());
        if self.through == 0
            || self.through >= end
            || self.added.windows(2).any(|w| w[0] >= w[1])
            || self.previous.windows(2).any(|w| w[0].name >= w[1].name)
            || self.disabled.windows(2).any(|w| w[0] >= w[1])
        {
            return Err(invalid());
        }
        for name in &self.added {
            specs.remove(name.as_str()).ok_or_else(invalid)?;
        }
        for t in &self.previous {
            if self.added.binary_search(&t.name).is_ok() || specs.insert(&t.name, t) == Some(t) {
                return Err(invalid());
            }
        }
        if self
            .disabled
            .iter()
            .any(|name| !specs.contains_key(name.as_str()))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn declarations(req: &crate::Request) -> Result<Vec<&crate::ToolSpec>, WireError> {
    let mut tools: Vec<_> = req.tools.iter().chain(&req.inactive_tools).collect();
    tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    if tools.windows(2).any(|w| w[0].name == w[1].name) {
        return Err(WireError::InvalidRequest(
            "duplicate masked tool name".into(),
        ));
    }
    Ok(tools)
}

fn replay(part: &ContentPart, role: Role, model: &ModelRef, api: WireFormat) -> bool {
    role == Role::Assistant && part.replay_matches(model, Some(api))
}

fn role(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn effort(effort: Effort) -> &'static str {
    effort.label()
}

/// Chat and Responses have no native tool error bit. Keep the diagnostic
/// verbatim, including any uncertainty about whether the operation took effect.
fn tool_text(text: &str, is_error: bool) -> std::borrow::Cow<'_, str> {
    match (is_error, text) {
        (false, _) => text.into(),
        (true, "") => "[Tool error]".into(),
        (true, _) => format!("[Tool error]\n{text}").into(),
    }
}

fn data_url(img: &ImageData) -> String {
    format!("data:{};base64,{}", img.media_type, img.data_b64)
}

fn packet(ev: &SseEvent) -> Result<Value, WireError> {
    if ev.data == crate::sse::INVALID_DATA {
        return Err(WireError::Codec("invalid UTF-8 in SSE data".into()));
    }
    let val: Value = serde_json::from_str(&ev.data).map_err(|err| protocol(err.to_string()))?;
    if !val.is_object() {
        return Err(protocol("expected an SSE JSON object"));
    }
    optional_str(&val, "type")?;
    if val["error"].is_object()
        || val["error"].is_string()
        || ev.event.as_deref() == Some("error")
        || matches!(tag(ev, &val), "error" | "response.failed")
    {
        let err = [val.get("error"), val.pointer("/response/error")]
            .into_iter()
            .flatten()
            .find(|err| err.is_object() || err.is_string())
            .unwrap_or(&val);
        return Err(provider_error(err));
    }
    Ok(val)
}

fn protocol(msg: impl Into<String>) -> WireError {
    WireError::Protocol(msg.into())
}

pub(crate) fn truncated(msg: &str) -> WireError {
    WireError::TruncatedStream(msg.into())
}

#[cfg(test)]
fn array(val: &Value) -> &[Value] {
    val.as_array().unwrap()
}

fn objects<'a>(val: &'a Value, key: &str) -> Result<&'a [Value], WireError> {
    match &val[key] {
        Value::Null => Ok(&[]),
        Value::Array(items) if items.iter().all(Value::is_object) => Ok(items),
        _ => Err(protocol(format!("expected an array of objects for {key}"))),
    }
}

fn optional_object<'a>(val: &'a Value, key: &str) -> Result<&'a Value, WireError> {
    match &val[key] {
        v @ (Value::Null | Value::Object(_)) => Ok(v),
        _ => Err(protocol(format!("invalid {key} object"))),
    }
}

fn optional_str<'a>(val: &'a Value, key: &str) -> Result<Option<&'a str>, WireError> {
    if val[key].is_null() {
        Ok(None)
    } else {
        field(val, key).map(Some)
    }
}

// A single alternative may omit its index. Never splice fragments from
// ambiguous alternatives into the same tool arguments.
fn selected<'a>(val: &'a Value, key: &str) -> Result<Option<&'a Value>, WireError> {
    let items = objects(val, key)?;
    let mut selected = None;
    for item in items {
        match item.get("index") {
            None if items.len() == 1 => {}
            Some(index) if index.as_u64() == Some(0) => {}
            Some(index) if index.is_u64() => continue,
            _ => return Err(protocol(format!("invalid index in {key}"))),
        }
        if selected.replace(item).is_some() {
            return Err(protocol(format!("duplicate index zero in {key}")));
        }
    }
    Ok(selected)
}

fn optional_count(val: &Value, key: &str) -> Result<Option<u64>, WireError> {
    if val[key].is_null() {
        Ok(None)
    } else {
        index(val, key).map(Some)
    }
}

fn num(val: &Value) -> u64 {
    val.as_u64().unwrap_or_default()
}

fn field<'a>(val: &'a Value, key: &str) -> Result<&'a str, WireError> {
    val[key]
        .as_str()
        .ok_or_else(|| protocol(format!("missing or invalid {key}")))
}

fn index(val: &Value, key: &str) -> Result<u64, WireError> {
    val[key]
        .as_u64()
        .ok_or_else(|| protocol(format!("missing or invalid {key}")))
}

fn tag<'a>(ev: &'a SseEvent, val: &'a Value) -> &'a str {
    val["type"]
        .as_str()
        .or(ev.event.as_deref())
        .unwrap_or_default()
}

fn args(raw: &str) -> Result<Value, WireError> {
    serde_json::from_str(raw).map_err(|err| protocol(format!("invalid tool arguments: {err}")))
}

fn object_args(val: Value) -> Result<Value, WireError> {
    crate::validate_tool_args(&val).map_err(protocol)?;
    Ok(val)
}

fn tool(id: &str, name: &str, args: Value) -> Result<ContentPart, WireError> {
    if id.is_empty() || name.is_empty() {
        return Err(protocol("empty tool call ID or name"));
    }
    Ok(ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args: object_args(args)?,
        replay: None,
    })
}

fn unique(parts: &[ContentPart]) -> Result<bool, WireError> {
    let mut ids = HashSet::new();
    for part in parts {
        if let ContentPart::ToolCall { id, .. } = part
            && !ids.insert(id)
        {
            return Err(protocol("duplicate tool call ID"));
        }
    }
    Ok(!ids.is_empty())
}

fn delta(id: &str, name: Option<&str>, raw: &str) -> StreamEvent {
    StreamEvent::ToolCallDelta {
        id: id.into(),
        name: name.map(str::to_owned),
        args_delta: raw.into(),
    }
}

pub(crate) enum Frame {
    Ignored,
    Progress(Vec<StreamEvent>),
}

impl Frame {
    pub(crate) fn done(&self) -> bool {
        matches!(self, Self::Progress(events) if matches!(events.last(), Some(StreamEvent::Done(_))))
    }

    // Only for continuations: starting a block or binding a call ID is
    // progress even when the initial payload is empty.
    fn continuation(event: StreamEvent) -> Self {
        match &event {
            StreamEvent::TextDelta(s)
            | StreamEvent::ReasoningDelta(s)
            | StreamEvent::ToolCallDelta {
                args_delta: s,
                name: None,
                ..
            } if s.is_empty() => Self::Ignored,
            _ => Self::Progress(vec![event]),
        }
    }

    fn events(self) -> Vec<StreamEvent> {
        match self {
            Self::Ignored => Vec::new(),
            Self::Progress(out) => out,
        }
    }
}

#[derive(Debug, Default)]
enum Terminal {
    #[default]
    Open,
    Done,
    Failed(WireError),
}

impl Terminal {
    fn replay(&self) -> Option<Result<Frame, WireError>> {
        match self {
            Self::Open => None,
            Self::Done => Some(Ok(Frame::Ignored)),
            Self::Failed(err) => Some(Err(err.clone())),
        }
    }

    fn record(&mut self, out: &Result<Frame, WireError>) {
        match out {
            Err(err) => *self = Self::Failed(err.clone()),
            Ok(frame) if frame.done() => *self = Self::Done,
            _ => {}
        }
    }

    fn finish(self, msg: &str) -> Result<Response, WireError> {
        Err(match self {
            Self::Open => truncated(msg),
            Self::Done => protocol("response already delivered"),
            Self::Failed(err) => err,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::{Message, ModelId, ModelRef, ProviderId, Request, Role};
    use serde_json::{Value, json};

    use super::*;

    pub(crate) fn request(provider: &str) -> Request {
        Request {
            model: ModelRef {
                provider: ProviderId(provider.into()),
                model: ModelId("model".into()),
            },
            system: vec!["instructions".into()],
            messages: vec![Message {
                role: Role::User,
                parts: vec![ContentPart::Text("hello".into())],
            }],
            tools: Vec::new(),
            max_output: 100,
            effort: Some(Effort::High),
            inactive_tools: Vec::new(),
            tool_history: None,
            settings_history: None,
            validated_tools: false,
            store_responses: false,
            continuation: None,
            native_summary: None,
            session_id: None,
            cache_retention: Default::default(),
        }
    }

    #[test]
    fn cache_retention_controls_provider_fields() {
        use crate::CacheRetention::{Long, None, Short};
        let mut req = request("openai");
        req.session_id = Some("session".into());
        assert_eq!(req.cache_retention, Short);
        for mode in [None, Short, Long] {
            req.cache_retention = mode;
            let val = anthropic::encode_request(&req).unwrap();
            let control = match mode {
                None => Option::None,
                Short => Some(json!({"type":"ephemeral"})),
                Long => Some(json!({"type":"ephemeral", "ttl":"1h"})),
            };
            for block in [&val["system"][0], &val["messages"][0]["content"][0]] {
                assert_eq!(block.get("cache_control"), control.as_ref());
            }
            let out = responses::encode_request(&req).unwrap();
            let codex = responses::encode_codex_request(&req);
            for body in [&out, &codex] {
                assert_eq!(
                    body.get("prompt_cache_key"),
                    (mode != None).then_some(&json!("session"))
                );
            }
            assert_eq!(
                out.get("prompt_cache_retention"),
                (mode == Long).then_some(&json!("24h"))
            );
            assert!(codex.get("prompt_cache_retention").is_none());
        }
    }

    #[test]
    fn explicit_off_is_not_a_provider_effort_string() {
        let mut req = request("test");
        req.effort = Some(Effort::Off);
        assert_eq!(serde_json::to_string(&req.effort).unwrap(), "\"Off\"");
        assert_eq!(
            serde_json::from_str::<Effort>("\"High\"").unwrap(),
            Effort::High
        );
        assert!(
            responses::encode_request(&req)
                .unwrap()
                .get("reasoning")
                .is_none()
        );
        assert!(
            responses::encode_codex_request(&req)
                .get("reasoning")
                .is_none()
        );
        assert!(
            chat::encode_request(&req, "max_tokens")
                .unwrap()
                .get("reasoning_effort")
                .is_none()
        );
        req.model.model.0 = "claude-opus-5".into();
        let out = anthropic::encode_request(&req).unwrap();
        assert_eq!(out["thinking"]["type"], "disabled");
        assert!(out.get("output_config").is_none());
    }

    pub(crate) fn done(mut out: Vec<StreamEvent>) -> Response {
        let Some(StreamEvent::Done(resp)) = out.pop() else {
            panic!("expected terminal response");
        };
        resp
    }

    #[test]
    fn empty_stream_fragments_do_not_extend_idle_deadlines() {
        for kind in [
            "response.output_text.delta",
            "response.reasoning_text.delta",
        ] {
            let ev = event(serde_json::json!({"type":kind,"delta":""}));
            let mut decoder = responses::ResponsesDecoder::new(crate::ProviderId("openai".into()));
            assert!(matches!(decoder.frame(&ev).unwrap(), Frame::Ignored));
        }
        let mut claude = anthropic::AnthropicDecoder::default();
        for val in [
            serde_json::json!({"type":"message_start","message":{}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ] {
            claude.feed(&event(val)).unwrap();
        }
        let ev = event(
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}),
        );
        assert!(matches!(claude.frame(&ev).unwrap(), Frame::Ignored));
        let usage = event(serde_json::json!({"type":"message_delta","usage":{"output_tokens":7}}));
        assert!(matches!(claude.frame(&usage).unwrap(), Frame::Progress(_)));
        assert!(matches!(claude.frame(&usage).unwrap(), Frame::Ignored));
        let mut google = gemini::GeminiDecoder::default();
        let ev = event(serde_json::json!({"candidates":[{"content":{"parts":[{"text":""}]}}]}));
        assert!(matches!(google.frame(&ev).unwrap(), Frame::Ignored));
    }

    pub(crate) fn event(val: Value) -> SseEvent {
        SseEvent {
            event: None,
            data: val.to_string(),
        }
    }

    #[test]
    fn recognizes_context_overflow_before_resource_exhausted() {
        for err in [
            serde_json::json!({"status":"RESOURCE_EXHAUSTED","message":"input token count exceeds maximum"}),
            serde_json::json!({"code":"RESOURCE_EXHAUSTED","type":"model_context_window_exceeded"}),
        ] {
            assert!(matches!(
                provider_error(&err),
                WireError::ContextOverflow(_)
            ));
        }
        let err = serde_json::json!({"status":"RESOURCE_EXHAUSTED","message":"requests per minute exceeded"});
        assert!(matches!(provider_error(&err), WireError::RateLimit { .. }));
    }
}
