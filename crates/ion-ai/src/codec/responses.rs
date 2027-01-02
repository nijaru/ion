mod complete;
mod request;
pub use request::{encode_codex_request, encode_request, requires_reasoning, supports_off};
#[cfg(feature = "http")]
pub(crate) use request::{encode_compact, encode_full, encode_stateless};

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::{ModelId, ProviderId, ResponsesMessage};

#[derive(Debug)]
pub struct ResponsesDecoder {
    provider: ProviderId,
    response_id: Option<String>,
    model: Option<ModelId>,
    api: WireFormat,
    slots: BTreeMap<u64, Slot>,
    ids: HashMap<String, u64>,
    items: BTreeMap<u64, Value>,
    terminal: Terminal,
    draft: Budget,
    closed: Budget,
    refused: bool,
}

#[derive(Debug)]
struct MessagePart {
    text: String,
    refusal: bool,
}

#[derive(Debug)]
enum Slot {
    Message {
        id: Option<String>,
        phase: Option<String>,
        text: BTreeMap<u64, MessagePart>,
    },
    Reasoning {
        id: Option<String>,
        text: String,
    },
    Call(Call),
    Other,
}

impl Slot {
    fn matches(&self, kind: &str) -> bool {
        match kind {
            "message" => matches!(self, Self::Message { .. }),
            "reasoning" => matches!(self, Self::Reasoning { .. }),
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
            response_id: None,
            model: None,
            api: WireFormat::Responses,
            slots: BTreeMap::new(),
            ids: HashMap::new(),
            items: BTreeMap::new(),
            terminal: Terminal::default(),
            draft: Budget::default(),
            closed: Budget::default(),
            refused: false,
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

    decoder_frames!();

    fn decode(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
        let val = packet(ev)?;
        let item = optional_object(&val, "item")?;
        let kind = tag(ev, &val);
        optional_object(&val, "response")?;
        let content = if item["type"] == "message" {
            objects(item, "content")?
        } else {
            &[]
        };
        if item["type"] == "function_call" {
            optional_str(item, "arguments")?;
        }
        self.draft
            .bind(&mut self.response_id, &val["response"], "id")?;
        // A terminal snapshot can omit earlier content. It must not turn a
        // refusal observed anywhere in the stream into an executable call.
        self.refused |= match kind {
            "response.refusal.delta" | "response.refusal.done" => true,
            "response.content_part.added" | "response.content_part.done" => {
                field(&val["part"], "type")? == "refusal"
            }
            "response.output_item.added" | "response.output_item.done" => {
                content.iter().any(|p| p["type"] == "refusal")
            }
            _ => false,
        };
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
                let refusal = kind == "response.refusal.delta";
                let part = text.entry(j).or_insert_with(|| MessagePart {
                    text: String::new(),
                    refusal,
                });
                if part.refusal != refusal {
                    return Err(protocol(
                        "Responses content changed between text and refusal",
                    ));
                }
                part.text.push_str(s);
                StreamEvent::TextDelta(s.into())
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let i = optional_index(&val, "output_index")?;
                let s = field(&val, "delta")?;
                self.ensure_open(i)?;
                self.draft
                    .add(usize::from(!self.slots.contains_key(&i)), s.len())?;
                let Slot::Reasoning { text, .. } =
                    self.slots.entry(i).or_insert_with(|| Slot::Reasoning {
                        id: None,
                        text: String::new(),
                    })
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
        Ok(Frame::continuation(event))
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
                let id = optional_str(item, "id")?;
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
                let raw = optional_str(item, "arguments")?.unwrap_or_default();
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
            "reasoning" => {
                let id = optional_str(item, "id")?;
                self.draft.metadata(id.map_or(0, str::len))?;
                Slot::Reasoning {
                    id: id.map(str::to_owned),
                    text: String::new(),
                }
            }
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
        if let Some(id) = self.known_id(i)
            && let Some(got) = item.get("id")
            && got.as_str() != Some(id)
        {
            return Err(protocol("Responses item ID changed at completion"));
        }
        Ok(())
    }

    fn known_id(&self, i: u64) -> Option<&str> {
        let added = match self.slots.get(&i) {
            Some(Slot::Message { id, .. } | Slot::Reasoning { id, .. }) => id.as_deref(),
            Some(Slot::Call(call)) => call.item_id.as_deref(),
            _ => None,
        };
        added.or_else(|| self.items.get(&i)?["id"].as_str())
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
