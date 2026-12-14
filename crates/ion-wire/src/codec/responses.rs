mod complete;
mod settings;
mod tools;

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::{
    ids::{IdFormat, Ids},
    *,
};
use crate::{
    CacheRetention, ModelId, ModelRef, ProviderId, Request, ResponsesMessage, prefix_hash_of,
};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    encode(req, req.continuation.as_ref())
}

#[cfg(feature = "http")]
pub(crate) fn encode_full(req: &Request) -> Result<Value, WireError> {
    encode(req, None)
}

pub fn encode_codex_request(req: &Request) -> Value {
    let mut out = body(req, &req.tools);
    let instructions = req
        .system
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    out["instructions"] = json!(if instructions.is_empty() {
        "You are a helpful assistant."
    } else {
        &instructions
    });
    out["include"] = json!(["reasoning.encrypted_content"]);
    out["tool_choice"] = json!("auto");
    out["parallel_tool_calls"] = json!(true);
    if let Some(e) = req.effort.filter(|e| *e != Effort::Off) {
        let e = if e == Effort::Minimal { Effort::Low } else { e };
        out["reasoning"] = reasoning(e);
    }
    let ids = Ids::new(&req.messages, IdFormat::Responses);
    out["input"] = json!(input(req, WireFormat::CodexResponses, 0, &ids, vec![]));
    out
}

fn encode(req: &Request, continuation: Option<&crate::Continuation>) -> Result<Value, WireError> {
    let mut changes = Vec::new();
    let mut out = tools::encode(req, &mut changes)?;
    if req.cache_retention == CacheRetention::Long {
        out["prompt_cache_retention"] = json!("24h");
    }
    out["max_output_tokens"] = json!(req.max_output);
    changes.extend(settings::encode(req, &mut out)?);
    changes.sort_by_key(|(through, _)| *through);
    if req.effort.is_some_and(|e| e != Effort::Off)
        || reasoning_model(&req.model.model.0)
        || reasoning_history(req)
    {
        out["include"] = json!(["reasoning.encrypted_content"]);
    }
    let ids = Ids::new(&req.messages, IdFormat::Responses);
    let mut start = 0;
    out["store"] = json!(req.store_responses);
    if let Some(c) = continuation.filter(|_| req.store_responses)
        && !c.response_id.is_empty()
        && prefix_hash_of(req, c.prefix_len) == Some(c.prefix_hash)
        // The server retained provider-generated IDs verbatim.
        && ids.preserves(&req.messages[..c.prefix_len])
        && req.messages[..c.prefix_len].iter().flat_map(|msg| &msg.parts)
            .all(|part| part.replay_matches(&req.model, Some(WireFormat::Responses)))
    {
        out["previous_response_id"] = json!(c.response_id);
        start = c.prefix_len;
    }
    out["input"] = json!(input(req, WireFormat::Responses, start, &ids, changes));
    Ok(out)
}

fn reasoning(e: Effort) -> Value {
    json!({"effort": effort(e), "summary": "auto"})
}

fn body<'a>(req: &Request, tools: impl IntoIterator<Item = &'a crate::ToolSpec>) -> Value {
    let mut out = json!({"model": req.model.model.0, "store": false, "stream": true});
    if req.cache_retention != CacheRetention::None
        && let Some(id) = &req.session_id
    {
        out["prompt_cache_key"] = json!(id);
    }
    let mut tools = tools.into_iter().peekable();
    if tools.peek().is_some() {
        out["tools"] = Value::Array(tools.map(tools::definition).collect());
    }
    out
}

fn reasoning_model(model: &str) -> bool {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    model.contains("codex")
        || ["o1", "o3", "o4", "gpt-5", "gpt-6"].iter().any(|p| {
            model
                .strip_prefix(p)
                .is_some_and(|s| s.is_empty() || s.starts_with(['-', '.']))
        })
}

fn reasoning_history(req: &Request) -> bool {
    req.messages.iter().any(|msg| {
        msg.parts
            .iter()
            .any(|part| reasoning_item(part, msg.role, req, WireFormat::Responses).is_some())
    })
}

fn reasoning_item<'a>(
    part: &'a ContentPart,
    role: Role,
    req: &Request,
    api: WireFormat,
) -> Option<&'a Value> {
    let ContentPart::Reasoning { sig: Some(sig), .. } = part else {
        return None;
    };
    (replay(part, role, &req.model, api)
        && sig.payload["type"] == "reasoning"
        && sig.payload["encrypted_content"]
            .as_str()
            .is_some_and(|s| !s.is_empty()))
    .then_some(&sig.payload)
}

fn image(img: &ImageData) -> Value {
    json!({"type":"input_image","image_url":data_url(img),"detail":"auto"})
}

fn input(
    req: &Request,
    api: WireFormat,
    start: usize,
    ids: &Ids<'_>,
    changes: Vec<(usize, Value)>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut answers = if changes.is_empty() {
        0
    } else {
        req.messages[..start]
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count()
    };
    let held = answers;
    let mut changes = changes
        .into_iter()
        .skip_while(move |(n, _)| *n < held || (start > 0 && *n == 0))
        .peekable();
    for msg in &req.messages[start..] {
        // Never separate a function call from its outputs.
        if msg.role != Role::Tool {
            while let Some((_, item)) = changes.next_if(|(n, _)| *n <= answers) {
                out.push(item);
            }
        }
        answers += usize::from(msg.role == Role::Assistant);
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
        let mut parts_in = msg.parts.iter().peekable();
        while let Some(part) = parts_in.next() {
            let item = match part {
                ContentPart::ResponsesText {
                    replay: Some(meta), ..
                } if replay(part, msg.role, &req.model, api) => {
                    let mut content = vec![output_text(part)];
                    while matches!(parts_in.peek(), Some(ContentPart::ResponsesText { replay: Some(next), .. }) if next == meta)
                    {
                        content.extend(parts_in.next().map(output_text));
                    }
                    let mut item = json!({"type":"message", "role":"assistant", "id":meta.id, "status":meta.status, "content":content});
                    if let Some(phase) = &meta.phase {
                        item["phase"] = json!(phase);
                    }
                    item
                }
                ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => {
                    parts.push(json!({"type":kind,"text":s}));
                    continue;
                }
                ContentPart::Image(img) => {
                    parts.push(image(img));
                    continue;
                }
                ContentPart::ToolCall {
                    id,
                    name,
                    args,
                    replay: meta,
                } => {
                    let call_id = ids.get(id);
                    if let Some(meta) = meta
                        .as_ref()
                        .filter(|_| replay(part, msg.role, &req.model, api) && call_id == id)
                    {
                        json!({"type":"function_call", "id":meta.id, "call_id":call_id, "name":name, "arguments":meta.arguments, "status":meta.status})
                    } else {
                        json!({"type":"function_call","call_id":call_id,"name":name,"arguments":args.to_string()})
                    }
                }
                ContentPart::ToolResult {
                    call_id,
                    text,
                    images,
                    ..
                } => {
                    let output = if images.is_empty() {
                        json!(text)
                    } else {
                        let mut parts = Vec::new();
                        if !text.is_empty() {
                            parts.push(json!({"type":"input_text","text":text}));
                        }
                        parts.extend(images.iter().map(image));
                        json!(parts)
                    };
                    json!({"type":"function_call_output","call_id":ids.get(call_id),"output":output})
                }
                ContentPart::Reasoning { .. } => {
                    let Some(item) = reasoning_item(part, msg.role, req, api) else {
                        continue;
                    };
                    item.clone()
                }
            };
            flush(&mut out, &mut parts);
            out.push(item);
        }
        flush(&mut out, &mut parts);
    }
    out.extend(changes.map(|(_, item)| item));
    out
}

fn output_text(part: &ContentPart) -> Value {
    match part {
        ContentPart::ResponsesText {
            text,
            refusal: true,
            ..
        } => json!({"type":"refusal", "refusal":text}),
        ContentPart::ResponsesText { text, .. } => {
            json!({"type":"output_text", "text":text, "annotations":[]})
        }
        _ => unreachable!("not a Responses message block"),
    }
}

#[derive(Debug)]
pub struct ResponsesDecoder {
    provider: ProviderId,
    model: Option<ModelId>,
    api: WireFormat,
    slots: BTreeMap<u64, Slot>,
    ids: HashMap<String, u64>,
    items: BTreeMap<u64, Value>,
    terminal: Terminal,
    draft: Budget,
    closed: Budget,
}

#[derive(Debug)]
enum Slot {
    Message {
        id: Option<String>,
        phase: Option<String>,
        text: BTreeMap<u64, String>,
    },
    Reasoning(String),
    Call(Call),
    Other,
}

impl Slot {
    fn matches(&self, kind: &str) -> bool {
        match kind {
            "message" => matches!(self, Self::Message { .. }),
            "reasoning" => matches!(self, Self::Reasoning(_)),
            "function_call" => matches!(self, Self::Call(_)),
            _ => matches!(self, Self::Other),
        }
    }
}

#[derive(Debug)]
struct Call {
    id: String,
    name: String,
    raw: String,
    item_id: Option<String>,
    args_done: bool,
}

impl Call {
    fn check_item(&self, item: &Value) -> Result<(), WireError> {
        if let (Some(id), Some(got)) = (&self.item_id, item.get("id"))
            && got.as_str() != Some(id)
        {
            return Err(protocol("Responses item ID changed at completion"));
        }
        Ok(())
    }
}

fn optional_index(val: &Value, key: &str) -> Result<u64, WireError> {
    if val.get(key).is_none() {
        Ok(0)
    } else {
        index(val, key)
    }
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
            model: None,
            api: WireFormat::Responses,
            slots: BTreeMap::new(),
            ids: HashMap::new(),
            items: BTreeMap::new(),
            terminal: Terminal::default(),
            draft: Budget::default(),
            closed: Budget::default(),
        }
    }

    pub fn for_model(provider: ProviderId, model: &str) -> Self {
        Self {
            model: Some(ModelId(model.into())),
            ..Self::new(provider)
        }
    }

    pub fn for_codex_model(provider: ProviderId, model: &str) -> Self {
        Self {
            api: WireFormat::CodexResponses,
            ..Self::for_model(provider, model)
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
        let item = &val["item"];
        let kind = tag(ev, &val);
        let event = match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                let i = optional_index(&val, "output_index")?;
                let j = optional_index(&val, "content_index")?;
                let s = field(&val, "delta")?;
                self.ensure_open(i)?;
                let slot = self.slots.entry(i).or_insert_with(|| Slot::Message {
                    id: None,
                    phase: None,
                    text: BTreeMap::new(),
                });
                let Slot::Message { text, .. } = slot else {
                    return Err(protocol("text delta for a non-message output"));
                };
                self.draft
                    .add(usize::from(!text.contains_key(&j)), s.len())?;
                text.entry(j).or_default().push_str(s);
                StreamEvent::TextDelta(s.into())
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let i = optional_index(&val, "output_index")?;
                let s = field(&val, "delta")?;
                self.ensure_open(i)?;
                self.draft
                    .add(usize::from(!self.slots.contains_key(&i)), s.len())?;
                let Slot::Reasoning(text) = self
                    .slots
                    .entry(i)
                    .or_insert_with(|| Slot::Reasoning(String::new()))
                else {
                    return Err(protocol("reasoning delta for a different output kind"));
                };
                text.push_str(s);
                StreamEvent::ReasoningDelta(s.into())
            }
            "response.output_item.added" => {
                return self.start(index(&val, "output_index")?, item);
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let i = index(&val, "output_index")?;
                let Some(Slot::Call(call)) = self.slots.get_mut(&i) else {
                    return Err(protocol("unknown Responses call index"));
                };
                if let Some(id) = val.get("item_id")
                    && (id.as_str().is_none() || id.as_str() != call.item_id.as_deref())
                {
                    return Err(protocol(
                        "Responses arguments item_id does not match its output index",
                    ));
                }
                if call.args_done || self.items.contains_key(&i) {
                    return Err(protocol("arguments after Responses call completion"));
                }
                if kind == "response.function_call_arguments.done" {
                    call.args_done = true;
                    let s = field(&val, "arguments")?;
                    if !call.raw.is_empty() && call.raw != s {
                        return Err(protocol("Responses arguments changed at completion"));
                    }
                    if call.raw.is_empty() {
                        self.draft.add(0, s.len())?;
                        call.raw = s.into();
                    }
                    return Ok(Frame::Progress(Vec::new()));
                }
                let s = field(&val, "delta")?;
                self.draft.add(0, s.len())?;
                call.raw.push_str(s);
                delta(&call.id, None, s)
            }
            "response.output_item.done" => {
                let i = index(&val, "output_index")?;
                self.ensure_open(i)?;
                self.check_item(i, item)?;
                complete::bound_item(&mut self.closed, item)?;
                if item["type"] == "function_call" {
                    self.register(i, field(item, "call_id")?)?;
                    if let Some(Slot::Call(call)) = self.slots.get(&i) {
                        call.check_item(item)?;
                    }
                }
                self.items.insert(i, item.clone());
                return Ok(Frame::Progress(Vec::new()));
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let resp = self.complete(&val["response"], kind)?;
                return Ok(Frame::Progress(vec![StreamEvent::Done(resp)]));
            }
            _ => return Ok(Frame::Ignored),
        };
        Ok(Frame::Progress(vec![event]))
    }

    pub fn finish(self) -> Result<Response, WireError> {
        self.terminal.finish("missing Responses terminal event")
    }

    fn start(&mut self, i: u64, item: &Value) -> Result<Frame, WireError> {
        self.ensure_open(i)?;
        if self.slots.contains_key(&i) {
            return Err(protocol("duplicate Responses output start"));
        }
        self.draft.add(1, 0)?;
        let slot = match field(item, "type")? {
            "message" => {
                let id = item["id"].as_str();
                let phase = item["phase"].as_str();
                self.draft
                    .add(0, id.map_or(0, str::len) + phase.map_or(0, str::len))?;
                Slot::Message {
                    id: id.map(str::to_owned),
                    phase: phase.map(str::to_owned),
                    text: BTreeMap::new(),
                }
            }
            "function_call" => {
                let id = field(item, "call_id")?;
                let name = field(item, "name")?;
                if id.is_empty() || name.is_empty() {
                    return Err(protocol("invalid Responses call start"));
                }
                let item_id = item.get("id").map(|_| field(item, "id")).transpose()?;
                self.register(i, id)?;
                let raw = item["arguments"].as_str().unwrap_or_default();
                self.draft.add(0, raw.len())?;
                self.draft
                    .metadata(id.len() + name.len() + item_id.map_or(0, str::len))?;
                Slot::Call(Call {
                    id: id.into(),
                    name: name.into(),
                    raw: raw.into(),
                    item_id: item_id.map(str::to_owned),
                    args_done: false,
                })
            }
            "reasoning" => Slot::Reasoning(String::new()),
            _ => Slot::Other,
        };
        let events = match &slot {
            Slot::Call(call) => vec![delta(&call.id, Some(&call.name), &call.raw)],
            _ => Vec::new(),
        };
        self.slots.insert(i, slot);
        Ok(Frame::Progress(events))
    }

    fn ensure_open(&self, i: u64) -> Result<(), WireError> {
        if self.items.contains_key(&i) {
            return Err(protocol("Responses output already closed"));
        }
        Ok(())
    }

    fn check_item(&self, i: u64, item: &Value) -> Result<(), WireError> {
        let kind = field(item, "type")?;
        if self.slots.get(&i).is_some_and(|slot| !slot.matches(kind))
            || self.items.get(&i).is_some_and(|prev| prev["type"] != kind)
        {
            return Err(protocol("Responses output changed kind"));
        }
        Ok(())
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
