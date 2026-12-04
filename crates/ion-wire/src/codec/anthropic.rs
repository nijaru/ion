use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};

use super::*;
use crate::{OpaqueSig, ProviderId, Request, StopReason, Usage};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    let mut sys: Vec<_> = req.system.iter().map(|s| text(s)).collect();
    let mut msgs = Vec::new();
    let mut input = req.messages.iter().peekable();
    while let Some(msg) = input.next() {
        if msg.role == Role::System {
            sys.extend(msg.parts.iter().filter_map(|part| match part {
                ContentPart::Text(s) => Some(text(s)),
                _ => None,
            }));
            continue;
        }
        let encode = |part| encode_part(part, &req.model.provider);
        let mut parts: Vec<_> = msg.parts.iter().filter_map(encode).collect();
        if msg.role == Role::Tool {
            while let Some(msg) = input.next_if(|msg| msg.role == Role::Tool) {
                parts.extend(msg.parts.iter().filter_map(encode));
            }
        }
        if !parts.is_empty() {
            let role = if msg.role == Role::Assistant {
                "assistant"
            } else {
                "user"
            };
            msgs.push(json!({"role":role,"content":parts}));
        }
    }
    let mut out = json!({"model":req.model.model.0,"max_tokens":req.max_output,"stream":true,"messages":msgs});
    if let Some(level) = req.effort {
        out["output_config"] = json!({"effort": effort(level)});
    }
    if !sys.is_empty() {
        // Earlier breakpoints can still hit when a later system block changes.
        for block in sys.iter_mut().rev().take(4) {
            block["cache_control"] = json!({"type":"ephemeral"});
        }
        out["system"] = json!(sys);
    }
    if !req.tools.is_empty() {
        out["tools"] = json!(
            req.tools
                .iter()
                .map(|t| json!({
                    "name":t.name,"description":t.description,"input_schema":t.schema
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(out)
}

fn text(s: &str) -> Value {
    json!({"type":"text","text":s})
}

fn image(img: &ImageData) -> Value {
    json!({"type":"image","source":{"type":"base64","media_type":img.media_type,"data":img.data_b64}})
}

fn encode_part(part: &ContentPart, provider: &ProviderId) -> Option<Value> {
    Some(match part {
        ContentPart::Text(s) => text(s),
        ContentPart::Image(img) => image(img),
        ContentPart::Reasoning { text: s, sig } => match sig {
            Some(sig) if &sig.provider == provider => {
                if let Some(sig) = sig.payload.as_str().filter(|s| !s.is_empty()) {
                    json!({"type":"thinking","thinking":s,"signature":sig})
                } else if sig.payload["type"] == "redacted_thinking" {
                    sig.payload.clone()
                } else {
                    return None;
                }
            }
            Some(_) if !s.is_empty() => text(s),
            _ => return None,
        },
        ContentPart::ToolCall { id, name, args } => {
            json!({"type":"tool_use","id":id,"name":name,"input":args})
        }
        ContentPart::ToolResult {
            call_id,
            text: s,
            images,
            is_error,
            ..
        } => {
            let mut content = vec![text(s)];
            content.extend(images.iter().map(image));
            json!({"type":"tool_result","tool_use_id":call_id,"content":content,"is_error":is_error})
        }
    })
}

#[derive(Debug)]
pub struct AnthropicDecoder {
    provider: ProviderId,
    blocks: BTreeMap<u64, Block>,
    ids: HashSet<String>,
    usage: Option<Usage>,
    input: u64,
    id: Option<String>,
    started: bool,
    stop: Option<StopReason>,
    terminal: Terminal,
    budget: Budget,
}

#[derive(Debug)]
enum Block {
    Text(String),
    Thinking {
        text: String,
        sig: String,
    },
    Tool {
        id: String,
        name: String,
        input: Option<Value>,
        input_len: usize,
        raw: String,
    },
    Redacted(Value),
    Ready(Option<ContentPart>),
    Other,
}

impl Default for AnthropicDecoder {
    fn default() -> Self {
        Self::new(ProviderId("anthropic".into()))
    }
}

impl AnthropicDecoder {
    pub fn new(provider: ProviderId) -> Self {
        Self {
            provider,
            blocks: BTreeMap::new(),
            ids: HashSet::new(),
            usage: None,
            input: 0,
            id: None,
            started: false,
            stop: None,
            terminal: Terminal::default(),
            budget: Budget::default(),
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
        let val = packet(ev)?;
        let kind = tag(ev, &val);
        if matches!(
            kind,
            "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
        ) && !self.started
        {
            return Err(protocol("Claude event before message_start"));
        }
        if self.stop.is_some()
            && matches!(
                kind,
                "content_block_start" | "content_block_delta" | "content_block_stop"
            )
        {
            return Err(protocol("Claude block event after stop reason"));
        }
        match kind {
            "message_start" => {
                if self.started {
                    return Err(protocol("duplicate Claude message start"));
                }
                self.started = true;
                self.id = val["message"]["id"].as_str().map(str::to_owned);
                self.usage(&val["message"]["usage"]);
            }
            "content_block_start" => return self.start(&val),
            "content_block_delta" => return self.update(&val),
            "content_block_stop" => self.close(index(&val, "index")?)?,
            "message_delta" => {
                if let Some(s) = val["delta"]["stop_reason"].as_str() {
                    if self.stop.is_some() {
                        return Err(protocol("duplicate Claude stop reason"));
                    }
                    self.stop = Some(match s {
                        "end_turn" | "stop_sequence" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        "model_context_window_exceeded" => {
                            return Err(WireError::ContextOverflow(s.into()));
                        }
                        "refusal" => StopReason::ContentFilter,
                        _ => StopReason::Other(s.into()),
                    });
                }
                self.usage(&val["usage"]);
            }
            "message_stop" => {
                let stop = self
                    .stop
                    .clone()
                    .ok_or_else(|| truncated("missing Claude stop reason"))?;
                let blocks = std::mem::take(&mut self.blocks);
                let mut parts = Vec::new();
                for block in blocks.into_values() {
                    match block {
                        Block::Ready(part) => parts.extend(part),
                        _ => return Err(truncated("unclosed Claude content block")),
                    }
                }
                if stop == StopReason::MaxTokens && !self.ids.is_empty() {
                    return Err(truncated(
                        "Claude stopped at the token limit during a tool call",
                    ));
                }
                if stop == StopReason::ToolUse && self.ids.is_empty() {
                    return Err(truncated("Claude reported tool use without a call"));
                }
                return Ok(Frame::Progress(vec![StreamEvent::Done(Response {
                    parts,
                    stop,
                    usage: self.usage,
                    response_id: self.id.take(),
                })]));
            }
            _ => return Ok(Frame::Ignored),
        }
        Ok(Frame::Progress(Vec::new()))
    }

    pub fn finish(self) -> Result<Response, WireError> {
        self.terminal.finish("missing Claude message_stop")
    }

    fn start(&mut self, val: &Value) -> Result<Frame, WireError> {
        let i = index(val, "index")?;
        if self.blocks.contains_key(&i) {
            return Err(protocol("duplicate Claude block index"));
        }
        let val = &val["content_block"];
        let mut out = Vec::new();
        self.budget.add(1, 0)?;
        let block = match val["type"].as_str() {
            Some("text") => {
                let s = field(val, "text")?;
                self.budget.add(0, s.len())?;
                if !s.is_empty() {
                    out.push(StreamEvent::TextDelta(s.into()));
                }
                Block::Text(s.into())
            }
            Some("thinking") => {
                let s = field(val, "thinking")?;
                self.budget.add(0, s.len())?;
                if !s.is_empty() {
                    out.push(StreamEvent::ReasoningDelta(s.into()));
                }
                let sig = val["signature"].as_str().unwrap_or_default();
                self.budget.metadata(sig.len())?;
                Block::Thinking {
                    text: s.into(),
                    sig: sig.into(),
                }
            }
            Some("redacted_thinking") => {
                field(val, "data")?;
                self.budget.metadata(serialized_len(val)?)?;
                Block::Redacted(val.clone())
            }
            Some("tool_use") => {
                let id = field(val, "id")?;
                let name = field(val, "name")?;
                if id.is_empty() || name.is_empty() || !self.ids.insert(id.into()) {
                    return Err(protocol("invalid or duplicate Claude tool call"));
                }
                self.budget.metadata(id.len().saturating_add(name.len()))?;
                let input = val.get("input").cloned().map(object_args).transpose()?;
                let input_len = input
                    .as_ref()
                    .map(serialized_len)
                    .transpose()?
                    .unwrap_or_default();
                self.budget.add(0, input_len)?;
                out.push(delta(id, Some(name), ""));
                Block::Tool {
                    id: id.into(),
                    name: name.into(),
                    input,
                    input_len,
                    raw: String::new(),
                }
            }
            _ => Block::Other,
        };
        self.blocks.insert(i, block);
        Ok(Frame::Progress(out))
    }

    fn update(&mut self, val: &Value) -> Result<Frame, WireError> {
        let block = self
            .blocks
            .get_mut(&index(val, "index")?)
            .ok_or_else(|| protocol("unknown Claude block index"))?;
        let val = &val["delta"];
        let ev = match (val["type"].as_str(), block) {
            (Some("text_delta"), Block::Text(buf)) => {
                let s = field(val, "text")?;
                self.budget.add(0, s.len())?;
                buf.push_str(s);
                StreamEvent::TextDelta(s.into())
            }
            (Some("thinking_delta"), Block::Thinking { text, .. }) => {
                let s = field(val, "thinking")?;
                self.budget.add(0, s.len())?;
                text.push_str(s);
                StreamEvent::ReasoningDelta(s.into())
            }
            (Some("signature_delta"), Block::Thinking { sig, .. }) => {
                let s = field(val, "signature")?;
                self.budget.metadata(s.len())?;
                sig.push_str(s);
                return Ok(Frame::Progress(Vec::new()));
            }
            (
                Some("input_json_delta"),
                Block::Tool {
                    id,
                    raw,
                    input,
                    input_len,
                    ..
                },
            ) => {
                let s = field(val, "partial_json")?;
                if !s.is_empty() && raw.is_empty() {
                    self.budget.release_bytes(*input_len);
                    *input = None;
                }
                self.budget.add(0, s.len())?;
                raw.push_str(s);
                delta(id, None, s)
            }
            (Some("text_delta" | "thinking_delta" | "signature_delta" | "input_json_delta"), _)
            | (_, Block::Ready(_)) => {
                return Err(protocol("Claude delta does not match its block"));
            }
            _ => return Ok(Frame::Ignored),
        };
        Ok(Frame::Progress(vec![ev]))
    }

    fn close(&mut self, i: u64) -> Result<(), WireError> {
        let block = self
            .blocks
            .get_mut(&i)
            .ok_or_else(|| protocol("unknown Claude block index"))?;
        let part = match std::mem::replace(block, Block::Other) {
            Block::Text(s) => Some(ContentPart::Text(s)),
            Block::Thinking { text, sig } => Some(ContentPart::Reasoning {
                text,
                sig: (!sig.is_empty()).then(|| OpaqueSig {
                    provider: self.provider.clone(),
                    payload: json!(sig),
                }),
            }),
            Block::Redacted(payload) => Some(ContentPart::Reasoning {
                text: String::new(),
                sig: Some(OpaqueSig {
                    provider: self.provider.clone(),
                    payload,
                }),
            }),
            Block::Tool {
                id,
                name,
                input,
                raw,
                ..
            } => Some(tool(
                &id,
                &name,
                if raw.is_empty() {
                    input.ok_or_else(|| protocol("missing Claude tool arguments"))?
                } else {
                    args(&raw)?
                },
            )?),
            Block::Other => None,
            Block::Ready(_) => return Err(protocol("duplicate Claude block stop")),
        };
        *block = Block::Ready(part);
        Ok(())
    }

    fn usage(&mut self, val: &Value) {
        if !val.is_object() {
            return;
        }
        let u = self.usage.get_or_insert_with(Usage::default);
        self.input = val["input_tokens"].as_u64().unwrap_or(self.input);
        u.output = val["output_tokens"].as_u64().unwrap_or(u.output);
        u.cache_read = val["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or(u.cache_read);
        u.cache_write = val["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or(u.cache_write);
        u.input = self
            .input
            .saturating_add(u.cache_read)
            .saturating_add(u.cache_write);
    }
}

#[cfg(test)]
mod tests;
