pub mod anthropic;
mod budget;
pub mod chat;
pub mod gemini;
#[cfg(test)]
mod limits;
pub mod responses;

use std::collections::HashSet;

use serde_json::Value;

use budget::{Budget, serialized_len};

use crate::{ContentPart, Effort, ImageData, Response, Role, SseEvent, StreamEvent, WireError};

fn role(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn effort(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::XHigh => "xhigh",
    }
}

fn data_url(img: &ImageData) -> String {
    format!("data:{};base64,{}", img.media_type, img.data_b64)
}

fn packet(ev: &SseEvent) -> Result<Value, WireError> {
    let val: Value = serde_json::from_str(&ev.data).map_err(|err| protocol(err.to_string()))?;
    if !val.is_object() {
        return Err(protocol("expected an SSE JSON object"));
    }
    if val["error"].is_object()
        || ev.event.as_deref() == Some("error")
        || val["type"] == "error"
        || val["type"] == "response.failed"
    {
        let err = val
            .get("error")
            .or_else(|| val.pointer("/response/error"))
            .unwrap_or(&val);
        return Err(provider_error(err));
    }
    Ok(val)
}

fn provider_error(err: &Value) -> WireError {
    let msg = err["message"].as_str().unwrap_or("provider stream error");
    let overflow = context_overflow(msg);
    let msg: String = msg.chars().take(512).collect();
    for code in [&err["code"], &err["type"], &err["status"]] {
        match code.as_str() {
            Some(
                "authentication_error"
                | "invalid_api_key"
                | "permission_error"
                | "UNAUTHENTICATED"
                | "PERMISSION_DENIED",
            ) => return WireError::Auth(msg),
            Some("rate_limit_error" | "rate_limit_exceeded" | "RESOURCE_EXHAUSTED") => {
                return WireError::RateLimit {
                    retry_after_ms: None,
                    msg,
                };
            }
            Some("previous_response_not_found") => return WireError::PreviousResponseNotFound(msg),
            Some(code) if context_overflow(code) => {
                return WireError::ContextOverflow(msg);
            }
            _ => {}
        }
    }
    if overflow {
        WireError::ContextOverflow(msg)
    } else {
        protocol(msg)
    }
}

pub(crate) fn context_overflow(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    matches!(
        s.as_str(),
        "context_length_exceeded" | "context_window_exceeded"
    ) || s.contains("maximum context length")
        || s.contains("context length exceeded")
        || s.contains("prompt is too long")
        || s.contains("input is too long")
        || s.contains("input token count exceeds")
        || (s.contains("context window")
            && ["exceed", "too long", "limit", "maximum"]
                .iter()
                .any(|p| s.contains(p)))
}

fn protocol(msg: impl Into<String>) -> WireError {
    WireError::Protocol(msg.into())
}

pub(crate) fn truncated(msg: &str) -> WireError {
    WireError::TruncatedStream(msg.into())
}

fn array(val: &Value) -> &[Value] {
    val.as_array().map_or(&[], Vec::as_slice)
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
    let val = serde_json::from_str(raw)
        .map_err(|err| protocol(format!("invalid tool arguments: {err}")))?;
    object_args(val)
}

fn object_args(val: Value) -> Result<Value, WireError> {
    if !val.is_object() {
        return Err(protocol("tool arguments must be a JSON object"));
    }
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

#[derive(Debug, Default)]
enum Terminal {
    #[default]
    Open,
    Done,
    Failed(WireError),
}

impl Terminal {
    fn replay(&self) -> Option<Result<Vec<StreamEvent>, WireError>> {
        match self {
            Self::Open => None,
            Self::Done => Some(Ok(Vec::new())),
            Self::Failed(err) => Some(Err(err.clone())),
        }
    }

    fn record(&mut self, out: &Result<Vec<StreamEvent>, WireError>) {
        match out {
            Err(err) => *self = Self::Failed(err.clone()),
            Ok(events) if matches!(events.last(), Some(StreamEvent::Done(_))) => *self = Self::Done,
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
    use serde_json::Value;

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
            continuation: None,
        }
    }

    pub(crate) fn done(mut out: Vec<StreamEvent>) -> Response {
        let Some(StreamEvent::Done(resp)) = out.pop() else {
            panic!("expected terminal response");
        };
        resp
    }

    pub(crate) fn event(val: Value) -> SseEvent {
        SseEvent {
            event: None,
            data: val.to_string(),
        }
    }
}
