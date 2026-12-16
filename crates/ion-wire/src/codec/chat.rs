use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{
    ids::{IdFormat, Ids},
    *,
};
use crate::{ModelId, OpaqueSig, ProviderId, ReplaySource, Request, StopReason, Usage};

const MAX_CALL_ID: usize = 256;

pub(crate) fn validate_token_field(token_field: &str) -> Result<(), WireError> {
    if !matches!(token_field, "max_tokens" | "max_completion_tokens") {
        return Err(WireError::InvalidRequest(
            "invalid Chat Completions token field".into(),
        ));
    }
    Ok(())
}

pub fn encode_request(req: &Request, token_field: &str) -> Result<Value, WireError> {
    validate_token_field(token_field)?;
    let mut msgs: Vec<_> = req
        .system
        .iter()
        .map(|s| json!({"role":"system","content":s}))
        .collect();
    let ids = Ids::new(&req.messages, IdFormat::Chat);
    let mut tool_media = Vec::new();
    for (index, msg) in req.messages.iter().enumerate() {
        if msg.role != Role::Tool && !tool_media.is_empty() {
            msgs.push(json!({"role":"user","content":std::mem::take(&mut tool_media)}));
        }
        let mut content = Vec::new();
        let mut calls = Vec::new();
        let mut reasoning = Vec::new();
        let api = WireFormat::ChatCompletions;
        for part in &msg.parts {
            match part {
                ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } if !s.is_empty() => content.push(text(s)),
                ContentPart::Image(img) => content.push(image(img)),
                ContentPart::Reasoning { text: s, sig, .. }
                    if replay(part, msg.role, &req.model, api) && sig.as_ref().is_none_or(|sig| sig.payload.is_null()) && !s.trim().is_empty() =>
                {
                    reasoning.push(s.as_str());
                }
                ContentPart::Text(_) | ContentPart::ResponsesText { .. } | ContentPart::Reasoning { .. } => {}
                ContentPart::ToolCall { id, name, args, .. } => calls.push(json!({
                    "type":"function","id":ids.get(index, id),"function":{"name":name,"arguments":args.to_string()}
                })),
                ContentPart::ToolResult {
                    call_id,
                    text: s,
                    images,
                    ..
                } => {
                    let s = if s.is_empty() && images.is_empty() { "(no output)" } else { s };
                    msgs.push(json!({"role":"tool","tool_call_id":ids.get(index, call_id),"content":s}));
                    content.extend(images.iter().map(image));
                }
            }
        }
        if msg.role == Role::Tool {
            // Image follow-ups must come after the entire parallel batch of tool responses.
            tool_media.extend(content);
        } else if !content.is_empty() || !calls.is_empty() {
            let mut val = json!({"role":role(msg.role)});
            if content.iter().all(|v| v["type"] == "text") && !content.is_empty() {
                val["content"] = json!(
                    content
                        .iter()
                        .filter_map(|v| v["text"].as_str())
                        .collect::<Vec<_>>()
                        // Assistant part boundaries can be signed stream fragments,
                        // not line breaks. Keep separate prompt blocks delimited.
                        .join(if msg.role == Role::Assistant {
                            ""
                        } else {
                            "\n"
                        })
                );
            } else if !content.is_empty() {
                val["content"] = json!(content);
            }
            if !calls.is_empty() {
                val["tool_calls"] = json!(calls);
            }
            if msg.role == Role::Assistant
                && (!reasoning.is_empty()
                    || matches!(req.model.provider.0.as_str(), "deepseek" | "xiaomi"))
            {
                // DeepSeek-compatible APIs require the field even after a tool-only reply.
                let field = if req.model.provider.0 == "openrouter" {
                    "reasoning"
                } else {
                    "reasoning_content"
                };
                val[field] = json!(reasoning.join("\n"));
            }
            msgs.push(val);
        }
    }
    if !tool_media.is_empty() {
        msgs.push(json!({"role":"user","content":tool_media}));
    }
    let mut out = json!({
        "model":req.model.model.0,"stream":true,"stream_options":{"include_usage":true},"messages":msgs
    });
    out[token_field] = json!(req.max_output);
    let level = req.effort.filter(|e| *e != Effort::Off);
    match req.model.provider.0.as_str() {
        "deepseek" | "xiaomi" => {
            out["thinking"] = json!({"type": if level.is_some() { "enabled" } else { "disabled" }});
            if req.model.provider.0 == "deepseek"
                && let Some(e) = level
            {
                out["reasoning_effort"] = json!(effort(e));
            }
        }
        "openrouter" => {
            if req.effort.is_some() {
                out["reasoning"] = json!({"effort": level.map_or("none", effort)});
            }
        }
        _ => {
            if let Some(e) = level {
                out["reasoning_effort"] = json!(effort(e));
            }
        }
    }
    if !req.tools.is_empty() {
        out["tools"] = json!(req.tools.iter().map(|t| json!({
            "type":"function","function":{"name":t.name,"description":t.description,"parameters":t.schema}
        })).collect::<Vec<_>>());
    }
    Ok(out)
}

fn text(s: &str) -> Value {
    json!({"type":"text","text":s})
}

fn image(img: &ImageData) -> Value {
    json!({"type":"image_url","image_url":{"url":data_url(img)}})
}

fn selected_choice(choices: &[Value]) -> Result<Option<&Value>, WireError> {
    let mut selected = None;
    for choice in choices {
        // A single choice may omit its index. Never splice fragments from
        // ambiguous alternatives into the same tool arguments.
        match choice.get("index") {
            None if choices.len() == 1 && choice.is_object() => {}
            Some(index) if index.as_u64() == Some(0) => {}
            Some(index) if index.is_u64() => continue,
            _ => return Err(protocol("invalid Chat Completions choice index")),
        }
        if selected.replace(choice).is_some() {
            return Err(protocol("duplicate Chat Completions choice zero"));
        }
    }
    Ok(selected)
}

fn empty_trailer(delta: &Value) -> bool {
    let Some(fields) = delta.as_object() else {
        return delta.is_null();
    };
    let empty = |v: &Value| v.is_null() || v == "";
    fields.iter().all(|(key, v)| match key.as_str() {
        "role" => v == "assistant",
        "content" => empty(v),
        "function_call" => {
            v.is_null()
                || v.as_object().is_some_and(|call| {
                    call.iter()
                        .all(|(k, v)| matches!(k.as_str(), "name" | "arguments") && empty(v))
                })
        }
        _ => false,
    })
}

#[derive(Debug, Default)]
pub struct ChatDecoder {
    provider: Option<ProviderId>,
    source: Option<ReplaySource>,
    parts: Vec<ContentPart>,
    calls: BTreeMap<u64, Call>,
    usage: Option<Usage>,
    id: Option<String>,
    response_model: Option<String>,
    finish_reason: Option<String>,
    malformed: bool,
    terminal: Terminal,
    budget: Budget,
}

#[derive(Debug, Default)]
struct Call {
    id: String,
    name: String,
    raw: String,
}

struct CallDelta<'a> {
    index: u64,
    id: Option<&'a str>,
    name: Option<&'a str>,
    args: &'a str,
}

impl<'a> CallDelta<'a> {
    fn parse(val: &'a Value) -> Result<Self, WireError> {
        fn optional<'a>(val: &'a Value, key: &str) -> Result<Option<&'a str>, WireError> {
            match &val[key] {
                Value::Null => Ok(None),
                Value::String(s) if s.is_empty() => Ok(None),
                _ => field(val, key).map(Some),
            }
        }

        if !val["type"].is_null() && val["type"] != "function" {
            return Err(protocol("unsupported Chat Completions tool type"));
        }
        let function = &val["function"];
        if !function.is_null() && !function.is_object() {
            return Err(protocol("invalid Chat Completions function delta"));
        }
        let id = optional(val, "id")?;
        if id.is_some_and(|id| id.len() > MAX_CALL_ID) {
            return Err(protocol("Chat Completions call ID exceeds 256 bytes"));
        }
        Ok(Self {
            index: index(val, "index")?,
            id,
            name: optional(function, "name")?,
            args: optional(function, "arguments")?.unwrap_or_default(),
        })
    }
}

impl ChatDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_provider(provider: ProviderId) -> Self {
        Self {
            provider: Some(provider),
            ..Self::default()
        }
    }

    pub fn for_model(provider: ProviderId, model: &str) -> Self {
        Self {
            source: Some(ReplaySource {
                scope: None,
                model: ModelRef {
                    provider: provider.clone(),
                    model: ModelId(model.into()),
                },
                api: Some(WireFormat::ChatCompletions),
            }),
            ..Self::with_provider(provider)
        }
    }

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

    fn decode(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
        if ev.data.trim() == "[DONE]" {
            let resp = self.complete()?;
            return Ok(Frame::Progress(vec![StreamEvent::Done(resp)]));
        }
        let val = packet(ev)?;
        // An alias may resolve to a different model, but fragments of a
        // single call must all come from the same response and model.
        for (key, slot) in [("id", &mut self.id), ("model", &mut self.response_model)] {
            if val[key].is_null() || val[key] == "" {
                continue;
            }
            let value = field(&val, key)?;
            match slot {
                Some(prior) if prior != value => {
                    return Err(protocol(format!(
                        "Chat Completions {key} changed during stream"
                    )));
                }
                Some(_) => {}
                None => {
                    self.budget.metadata(value.len())?;
                    *slot = Some(value.into());
                }
            }
        }
        let choice = selected_choice(array(&val["choices"]))?;
        let usage = if val["usage"].is_object() {
            &val["usage"]
        } else {
            choice.and_then(|c| c.get("usage")).unwrap_or(&Value::Null)
        };
        let prior = self.finish_reason.is_some();
        let old = self.usage.unwrap_or_default();
        if usage.is_object() {
            let next = Usage {
                input: usage["prompt_tokens"].as_u64().unwrap_or(old.input),
                output: usage["completion_tokens"].as_u64().unwrap_or(old.output),
                cache_read: usage["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
                    .unwrap_or(old.cache_read),
                cache_write: usage["prompt_tokens_details"]["cache_write_tokens"]
                    .as_u64()
                    .unwrap_or(old.cache_write),
            };
            if next != old {
                self.usage = Some(next);
            }
        }
        let mut out = Events::default();
        if let Some(c) = choice {
            let val = &c["delta"];
            let reason = c["finish_reason"].as_str();
            if let Some(native) = c["native_finish_reason"].as_str()
                && self.provider.as_ref().is_some_and(|p| p.0 == "openrouter")
            {
                self.malformed |= native.eq_ignore_ascii_case("MALFORMED_RESPONSE");
            }
            if let Some(finished) = &self.finish_reason {
                // Some proxies repeat the finished choice with final usage.
                // Never process another delta or change the original stop.
                let empty = val.is_null() || val.as_object().is_some_and(|v| v.is_empty());
                let unchanged = c["finish_reason"].is_null() && empty;
                let trailer = usage.is_object()
                    && (c["finish_reason"].is_null() || reason == Some(finished.as_str()))
                    && empty_trailer(val);
                if !unchanged && !trailer {
                    return Err(protocol(
                        "Chat Completions choice changed after finish_reason",
                    ));
                }
            } else {
                self.delta(val, &mut out)?;
                if let Some(s) = reason {
                    if matches!(s, "error" | "network_error") {
                        return Err(truncated(&format!("Chat Completions finish_reason: {s}")));
                    }
                    self.finish_reason = Some(s.into());
                }
            }
        }
        if !out.buffered
            && out.events.is_empty()
            && self.usage.unwrap_or_default() == old
            && prior == self.finish_reason.is_some()
        {
            Ok(Frame::Ignored)
        } else {
            Ok(Frame::Progress(out.events))
        }
    }

    fn delta(&mut self, val: &Value, out: &mut Events) -> Result<(), WireError> {
        if let Some(s) = val["reasoning_content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| val["reasoning"].as_str().filter(|s| !s.is_empty()))
        {
            let new = !matches!(self.parts.last(), Some(ContentPart::Reasoning { .. }));
            self.budget.add(usize::from(new), s.len())?;
            match self.parts.last_mut() {
                Some(ContentPart::Reasoning { text, .. }) => text.push_str(s),
                _ => self.parts.push(ContentPart::Reasoning {
                    text: s.into(),
                    sig: self.provider.clone().map(|provider| OpaqueSig {
                        provider,
                        payload: Value::Null,
                    }),
                    source: self.source.clone(),
                }),
            }
            out.push(s.len(), || StreamEvent::ReasoningDelta(s.into()))?;
        }
        for s in [val["content"].as_str(), val["refusal"].as_str()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
        {
            let new = !matches!(self.parts.last(), Some(ContentPart::Text(_)));
            self.budget.add(usize::from(new), s.len())?;
            match self.parts.last_mut() {
                Some(ContentPart::Text(buf)) => buf.push_str(s),
                _ => self.parts.push(ContentPart::Text(s.into())),
            }
            out.push(s.len(), || StreamEvent::TextDelta(s.into()))?;
        }
        if let Some(calls) = val.get("tool_calls").filter(|v| !v.is_null()) {
            let calls = calls
                .as_array()
                .ok_or_else(|| protocol("invalid Chat Completions tool_calls"))?;
            // An index identifies one call per delta, reused across frames.
            let mut seen = HashSet::new();
            for call in calls {
                let fragment = CallDelta::parse(call)?;
                if calls.len() > 1 && !seen.insert(fragment.index) {
                    return Err(protocol("duplicate Chat Completions tool index in delta"));
                }
                self.update(fragment, out)?;
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Response, WireError> {
        match self.terminal {
            Terminal::Open => self.complete(),
            terminal => terminal.finish("missing Chat Completions finish_reason"),
        }
    }

    fn update(&mut self, fragment: CallDelta<'_>, out: &mut Events) -> Result<(), WireError> {
        let CallDelta {
            index,
            id,
            name,
            args: raw,
        } = fragment;
        self.budget
            .add(usize::from(!self.calls.contains_key(&index)), 0)?;
        let call = self.calls.entry(index).or_default();
        let unbound = call.id.is_empty();
        if let Some(id) = id {
            if !unbound && call.id != id {
                return Err(protocol("Chat Completions call ID changed"));
            }
            if unbound {
                self.budget.metadata(id.len())?;
                call.id = id.into();
            }
        }
        let name = name.filter(|s| *s != call.name);
        if let Some(s) = name {
            self.budget.metadata(s.len())?;
            call.name.push_str(s);
        }
        self.budget.add(0, raw.len())?;
        call.raw.push_str(raw);
        // A stream index is local to this response; observers need the provider ID.
        if call.id.is_empty() {
            out.buffered |= name.is_some() || !raw.is_empty();
            return Ok(());
        }
        // Repeated call metadata is not progress and must not reset SSE idle time.
        if !unbound && name.is_none() && raw.is_empty() {
            return Ok(());
        }
        let (name, raw) = if unbound {
            (
                (!call.name.is_empty()).then_some(call.name.as_str()),
                call.raw.as_str(),
            )
        } else {
            (name, raw)
        };
        out.push(call.id.len() + name.map_or(0, str::len) + raw.len(), || {
            delta(&call.id, name, raw)
        })
    }

    fn complete(&mut self) -> Result<Response, WireError> {
        let mut stop = match self.finish_reason.as_deref() {
            Some("stop") => StopReason::EndTurn,
            Some("tool_calls" | "function_call") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::ContentFilter,
            Some(s) => StopReason::Other(s.into()),
            None => return Err(truncated("missing Chat Completions finish_reason")),
        };
        // OpenRouter can report a clean stop after Gemini produced only reasoning.
        if self.malformed
            && stop == StopReason::EndTurn
            && self.calls.is_empty()
            && !self
                .parts
                .iter()
                .any(|p| matches!(p, ContentPart::Text(s) if !s.trim().is_empty()))
        {
            return Err(truncated(
                "OpenRouter returned no visible output (MALFORMED_RESPONSE)",
            ));
        }
        if !self.calls.is_empty() && stop == StopReason::MaxTokens {
            return Err(truncated(
                "Chat Completions stopped at the token limit during a tool call",
            ));
        }
        for call in self.calls.values() {
            self.parts
                .push(tool(&call.id, &call.name, args(&call.raw)?)?);
        }
        if unique(&self.parts)? {
            if stop == StopReason::EndTurn {
                stop = StopReason::ToolUse;
            }
        } else if stop == StopReason::ToolUse {
            return Err(truncated(
                "Chat Completions reported tool calls without a call",
            ));
        }
        Ok(Response {
            parts: std::mem::take(&mut self.parts),
            stop,
            usage: self.usage,
            response_id: self.id.take(),
        })
    }
}

#[derive(Default)]
struct Events {
    buffered: bool,
    events: Vec<StreamEvent>,
    bytes: usize,
}

impl Events {
    fn push(&mut self, bytes: usize, event: impl FnOnce() -> StreamEvent) -> Result<(), WireError> {
        self.bytes = self.bytes.saturating_add(bytes);
        let n = self.events.len();
        let capacity = (n + 1).next_power_of_two().max(4);
        if self
            .bytes
            .saturating_add(capacity * size_of::<StreamEvent>())
            > budget::MAX_BYTES
        {
            return Err(protocol("queued Chat Completions deltas exceed 16 MiB"));
        }
        if self.events.capacity() < capacity {
            self.events.reserve_exact(capacity - n);
        }
        self.events.push(event());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
