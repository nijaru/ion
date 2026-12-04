mod complete;

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::*;
use crate::{ProviderId, Request, prefix_hash_of};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    encode(req, req.continuation.as_ref())
}

#[cfg(feature = "http")]
pub(crate) fn encode_full(req: &Request) -> Result<Value, WireError> {
    encode(req, None)
}

fn encode(req: &Request, continuation: Option<&crate::Continuation>) -> Result<Value, WireError> {
    let mut out = json!({
        "model": req.model.model.0, "store": false, "stream": true,
        "max_output_tokens": req.max_output,
        "include": ["reasoning.encrypted_content"]
    });
    if !req.system.is_empty() {
        out["instructions"] = json!(req.system.join("\n\n"));
    }
    if let Some(e) = req.effort {
        out["reasoning"] = json!({"effort": effort(e)});
    }
    let mut start = 0;
    if let Some(c) = continuation.filter(|c| c.stateful) {
        out["store"] = json!(true);
        if !c.response_id.is_empty() && prefix_hash_of(req, c.prefix_len) == Some(c.prefix_hash) {
            out["previous_response_id"] = json!(c.response_id);
            start = c.prefix_len;
        }
    }
    out["input"] = json!(input(req, start));
    if !req.tools.is_empty() {
        out["tools"] = json!(
            req.tools
                .iter()
                .map(|t| json!({
                    "type": "function", "name": t.name, "description": t.description,
                    "parameters": t.schema, "strict": false
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(out)
}

fn image(img: &ImageData) -> Value {
    json!({"type":"input_image","image_url":data_url(img),"detail":"auto"})
}

fn input(req: &Request, start: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for msg in &req.messages[start..] {
        let mut parts = Vec::new();
        let role = if msg.role == Role::Tool {
            "user"
        } else {
            role(msg.role)
        };
        let flush = |out: &mut Vec<_>, parts: &mut Vec<_>| {
            if !parts.is_empty() {
                out.push(json!({"role": role, "content": std::mem::take(parts)}));
            }
        };
        let kind = if msg.role == Role::Assistant {
            "output_text"
        } else {
            "input_text"
        };
        for part in &msg.parts {
            let item = match part {
                ContentPart::Text(s) => {
                    parts.push(json!({"type":kind,"text":s}));
                    continue;
                }
                ContentPart::Image(img) => {
                    parts.push(image(img));
                    continue;
                }
                ContentPart::ToolCall { id, name, args } => {
                    json!({"type":"function_call","call_id":id,"name":name,"arguments":args.to_string()})
                }
                ContentPart::ToolResult {
                    call_id,
                    text,
                    images,
                    ..
                } => {
                    let mut body = vec![json!({"type":"input_text","text":text})];
                    body.extend(images.iter().map(image));
                    json!({"type":"function_call_output","call_id":call_id,"output":body})
                }
                ContentPart::Reasoning { text, sig } => match sig {
                    Some(sig) if sig.provider == req.model.provider => {
                        if sig.payload["type"] != "reasoning" {
                            continue;
                        }
                        sig.payload.clone()
                    }
                    Some(_) if !text.is_empty() => {
                        parts.push(json!({"type":kind,"text":text}));
                        continue;
                    }
                    _ => continue,
                },
            };
            flush(&mut out, &mut parts);
            out.push(item);
        }
        flush(&mut out, &mut parts);
    }
    out
}

#[derive(Debug)]
pub struct ResponsesDecoder {
    provider: ProviderId,
    calls: BTreeMap<u64, Call>,
    ids: HashMap<String, u64>,
    items: BTreeMap<u64, Value>,
    text: BTreeMap<(u64, u64), String>,
    reasoning: BTreeMap<u64, String>,
    terminal: Terminal,
    draft: Budget,
    closed: Budget,
}

#[derive(Debug)]
struct Call {
    id: String,
    name: String,
    raw: String,
}

impl Default for ResponsesDecoder {
    fn default() -> Self {
        Self::new(ProviderId("openai".into()))
    }
}

impl ResponsesDecoder {
    pub fn new(provider: ProviderId) -> Self {
        Self {
            provider,
            calls: BTreeMap::new(),
            ids: HashMap::new(),
            items: BTreeMap::new(),
            text: BTreeMap::new(),
            reasoning: BTreeMap::new(),
            terminal: Terminal::default(),
            draft: Budget::default(),
            closed: Budget::default(),
        }
    }

    pub fn feed(&mut self, ev: &SseEvent) -> Result<Vec<StreamEvent>, WireError> {
        if let Some(out) = self.terminal.replay() {
            return out;
        }
        let out = self.decode(ev);
        self.terminal.record(&out);
        out
    }

    fn decode(&mut self, ev: &SseEvent) -> Result<Vec<StreamEvent>, WireError> {
        let val = packet(ev)?;
        let item = &val["item"];
        let event = match tag(ev, &val) {
            "response.output_text.delta" | "response.refusal.delta" => {
                let i = val["output_index"].as_u64().unwrap_or_default();
                let j = val["content_index"].as_u64().unwrap_or_default();
                let s = field(&val, "delta")?;
                self.draft
                    .add(usize::from(!self.text.contains_key(&(i, j))), s.len())?;
                self.text.entry((i, j)).or_default().push_str(s);
                StreamEvent::TextDelta(s.into())
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let i = val["output_index"].as_u64().unwrap_or_default();
                let s = field(&val, "delta")?;
                self.draft
                    .add(usize::from(!self.reasoning.contains_key(&i)), s.len())?;
                self.reasoning.entry(i).or_default().push_str(s);
                StreamEvent::ReasoningDelta(s.into())
            }
            "response.output_item.added" if item["type"] == "function_call" => {
                let i = index(&val, "output_index")?;
                let id = field(item, "call_id")?;
                let name = field(item, "name")?;
                if id.is_empty() || name.is_empty() || self.calls.contains_key(&i) {
                    return Err(protocol("invalid or duplicate Responses call start"));
                }
                self.register(i, id)?;
                let raw = item["arguments"].as_str().unwrap_or_default();
                self.draft.add(1, raw.len())?;
                self.draft.metadata(id.len().saturating_add(name.len()))?;
                self.calls.insert(
                    i,
                    Call {
                        id: id.into(),
                        name: name.into(),
                        raw: raw.into(),
                    },
                );
                delta(id, Some(name), raw)
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let i = index(&val, "output_index")?;
                let call = self
                    .calls
                    .get_mut(&i)
                    .ok_or_else(|| protocol("unknown Responses call index"))?;
                if self.items.contains_key(&i) {
                    return Err(protocol("arguments after Responses call completion"));
                }
                if tag(ev, &val).ends_with(".done") {
                    let s = field(&val, "arguments")?;
                    if !call.raw.is_empty() && call.raw != s {
                        return Err(protocol("Responses arguments changed at completion"));
                    }
                    if call.raw.is_empty() {
                        self.draft.add(0, s.len())?;
                        call.raw = s.into();
                    }
                    return Ok(Vec::new());
                }
                let s = field(&val, "delta")?;
                self.draft.add(0, s.len())?;
                call.raw.push_str(s);
                delta(&call.id, None, s)
            }
            "response.output_item.done" => {
                let i = index(&val, "output_index")?;
                if self.items.contains_key(&i) {
                    return Err(protocol("duplicate Responses output item"));
                }
                if item["type"] == "function_call" {
                    self.register(i, field(item, "call_id")?)?;
                }
                complete::bound_item(&mut self.closed, item)?;
                self.items.insert(i, item.clone());
                return Ok(Vec::new());
            }
            "response.completed" | "response.incomplete" => {
                let resp =
                    self.complete(&val["response"], tag(ev, &val) == "response.incomplete")?;
                return Ok(vec![StreamEvent::Done(resp)]);
            }
            _ => return Ok(Vec::new()),
        };
        Ok(vec![event])
    }

    pub fn finish(self) -> Result<Response, WireError> {
        self.terminal.finish("missing Responses terminal event")
    }

    fn register(&mut self, i: u64, id: &str) -> Result<(), WireError> {
        if self.ids.get(id).is_some_and(|&j| i != j) {
            return Err(protocol("duplicate tool call ID"));
        }
        self.ids.insert(id.into(), i);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
