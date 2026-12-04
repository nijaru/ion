use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};

use super::*;
use crate::{OpaqueSig, ProviderId, Request, StopReason, Usage, types::prefix_len};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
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
    if let Some(c) = &req.continuation
        && !c.response_id.is_empty()
        && let Some(n) = prefix_len(req, &c.prefix_hash)
    {
        out["previous_response_id"] = json!(c.response_id);
        start = n;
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
                self.text.entry((i, j)).or_default().push_str(s);
                StreamEvent::TextDelta(s.into())
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let i = val["output_index"].as_u64().unwrap_or_default();
                let s = field(&val, "delta")?;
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
                    call.raw = s.into();
                    return Ok(Vec::new());
                }
                let s = field(&val, "delta")?;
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

    fn call_part(&self, i: u64, item: &Value) -> Result<ContentPart, WireError> {
        let id = field(item, "call_id")?;
        let name = field(item, "name")?;
        let raw = field(item, "arguments")?;
        if let Some(call) = self.calls.get(&i)
            && (call.id != id || call.name != name || (!call.raw.is_empty() && call.raw != raw))
        {
            return Err(protocol("Responses call changed at completion"));
        }
        tool(id, name, args(raw)?)
    }

    fn complete(&self, val: &Value, incomplete: bool) -> Result<Response, WireError> {
        if !val.is_object() {
            return Err(protocol("missing Responses terminal response"));
        }
        let status = if incomplete {
            "incomplete"
        } else {
            "completed"
        };
        if val["status"].as_str().is_some_and(|s| s != status) {
            return Err(protocol(
                "Responses terminal status disagrees with its event",
            ));
        }
        let reason = val
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str);
        let mut stop = match (incomplete, reason) {
            (false, _) => StopReason::EndTurn,
            (true, Some("content_filter")) => StopReason::ContentFilter,
            (true, Some("max_output_tokens") | None) => StopReason::MaxTokens,
            (true, Some(s)) => StopReason::Other(s.into()),
        };

        let items: BTreeMap<_, _> = if let Some(out) = val["output"].as_array() {
            out.iter().enumerate().map(|(i, v)| (i as u64, v)).collect()
        } else {
            self.items.iter().map(|(&i, v)| (i, v)).collect()
        };
        let order: BTreeSet<_> = items
            .keys()
            .copied()
            .chain(self.text.keys().map(|&(i, _)| i))
            .chain(self.reasoning.keys().copied())
            .collect();
        let mut parts = Vec::new();
        let mut ids = HashSet::new();
        for i in order {
            let item = items.get(&i).copied().unwrap_or(&Value::Null);
            match item["type"].as_str() {
                Some("function_call") => {
                    let id = field(item, "call_id")?;
                    if !ids.insert(id) || self.ids.get(id).is_some_and(|&j| j != i) {
                        return Err(protocol("duplicate tool call ID"));
                    }
                    if incomplete {
                        continue;
                    }
                    if unfinished(item) {
                        return Err(truncated("Responses function call is incomplete"));
                    }
                    let part = self.call_part(i, item)?;
                    if let Some(prev) = self.items.get(&i)
                        && (prev["type"] != "function_call"
                            || unfinished(prev)
                            || self.call_part(i, prev)? != part)
                    {
                        return Err(protocol(
                            "Responses completed call disagrees with output_item.done",
                        ));
                    }
                    parts.push(part);
                }
                Some("message") | None => {
                    let content = array(&item["content"]);
                    if !incomplete
                        && item.is_null()
                        && let Some(text) = self.reasoning.get(&i)
                    {
                        parts.push(ContentPart::Reasoning {
                            text: text.clone(),
                            sig: None,
                        });
                    }
                    for part in content {
                        let s = match part["type"].as_str() {
                            Some("output_text") => field(part, "text")?,
                            Some("refusal") => field(part, "refusal")?,
                            _ => continue,
                        };
                        parts.push(ContentPart::Text(s.into()));
                    }
                    parts.extend(
                        self.text
                            .range((i, content.len() as u64)..=(i, u64::MAX))
                            .map(|(_, s)| ContentPart::Text(s.clone())),
                    );
                }
                Some("reasoning") if !incomplete => {
                    let text = array(&item["summary"])
                        .iter()
                        .filter_map(|v| v["text"].as_str())
                        .collect::<String>();
                    let text = if text.is_empty() {
                        self.reasoning.get(&i).cloned().unwrap_or_default()
                    } else {
                        text
                    };
                    let sig = item["encrypted_content"].as_str().map(|_| OpaqueSig {
                        provider: self.provider.clone(),
                        payload: item.clone(),
                    });
                    parts.push(ContentPart::Reasoning { text, sig });
                }
                _ => {}
            }
        }
        if !incomplete
            && self.ids.iter().any(|(id, i)| {
                items
                    .get(i)
                    .is_none_or(|v| v["type"] != "function_call" || v["call_id"] != *id)
            })
        {
            return Err(truncated("Responses terminal event omitted an open call"));
        }
        if !incomplete && !ids.is_empty() {
            stop = StopReason::ToolUse;
        }
        let usage = &val["usage"];
        Ok(Response {
            parts,
            stop,
            response_id: val["id"].as_str().map(str::to_owned),
            usage: usage.is_object().then(|| Usage {
                input: num(&usage["input_tokens"]),
                output: num(&usage["output_tokens"]),
                cache_read: num(&usage["input_tokens_details"]["cached_tokens"]),
                cache_write: num(&usage["input_tokens_details"]["cache_write_tokens"]),
            }),
        })
    }
}

fn unfinished(item: &Value) -> bool {
    matches!(
        item["status"].as_str(),
        Some("incomplete" | "in_progress" | "failed")
    )
}

#[cfg(test)]
mod tests;
