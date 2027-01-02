use std::collections::HashSet;

use super::*;
use crate::{OpaqueSig, ReplaySource, ResponsesCall, ResponsesStatus, StopReason, Usage};

impl ResponsesDecoder {
    fn call_part(&self, i: u64, item: &Value) -> Result<ContentPart, WireError> {
        let id = field(item, "call_id")?;
        let name = field(item, "name")?;
        let raw = field(item, "arguments")?;
        if let Some(Slot::Call(call)) = self.slots.get(&i)
            && (call.id != id
                || call.name != name
                || ((call.args_done || !call.raw.is_empty()) && call.raw != raw))
        {
            return Err(protocol("Responses call changed at completion"));
        }
        tool(id, name, args(raw)?)
    }

    fn message(&self, i: u64, item: &Value, model: &Option<ModelRef>) -> Option<ResponsesMessage> {
        let id = item["id"].as_str().or_else(|| self.known_id(i))?;
        let phase = item["phase"]
            .as_str()
            .or_else(|| self.items.get(&i)?["phase"].as_str())
            .or_else(|| match self.slots.get(&i) {
                Some(Slot::Message { phase, .. }) => phase.as_deref(),
                _ => None,
            });
        Some(ResponsesMessage {
            scope: None,
            model: model.clone(),
            api: Some(self.api),
            id: id.into(),
            status: ResponsesStatus::Completed,
            phase: phase.map(str::to_owned),
        })
    }

    fn output<'a>(
        &'a self,
        val: &'a Value,
        incomplete: bool,
    ) -> Result<BTreeMap<u64, &'a Value>, WireError> {
        let mut items = BTreeMap::new();
        match val {
            Value::Array(out) => {
                let mut budget = Budget::default();
                for (i, item) in out.iter().enumerate() {
                    self.check_item(i as u64, item)?;
                    bound_item(&mut budget, item)?;
                    items.insert(i as u64, item);
                }
            }
            Value::Null => {}
            _ => return Err(protocol("invalid Responses output array")),
        }
        // A sparse terminal snapshot can omit closed text or signed reasoning,
        // but it cannot authorize an omitted executable call.
        for (&i, item) in &self.items {
            if item["type"] != "function_call" {
                items.entry(i).or_insert(item);
            }
        }
        if !incomplete {
            for (id, i) in &self.ids {
                let Some(item) = items.get(i) else {
                    return Err(truncated("Responses terminal event omitted an open call"));
                };
                if item["call_id"] != *id {
                    return Err(protocol("Responses call ID changed at completion"));
                }
            }
        }
        for &i in self.slots.keys() {
            items.entry(i).or_insert(&Value::Null);
        }
        Ok(items)
    }

    pub(super) fn complete(&mut self, val: &Value, event: &str) -> Result<Response, WireError> {
        if !val.is_object() {
            return Err(protocol("missing Responses terminal response"));
        }
        if !val["error"].is_null() || val["status"] == "failed" {
            return Err(provider_error(&val["error"]));
        }
        let incomplete = match (event, val.get("status")) {
            ("response.done", None) => !val["incomplete_details"].is_null(),
            ("response.incomplete", None) => true,
            ("response.completed", None) => false,
            (_, Some(s)) if s == "completed" && event != "response.incomplete" => false,
            (_, Some(s)) if s == "incomplete" && event != "response.completed" => true,
            _ => {
                return Err(protocol(
                    "unsuccessful or inconsistent Responses terminal status",
                ));
            }
        };
        if !incomplete && !val["incomplete_details"].is_null() {
            return Err(protocol("completed response has incomplete details"));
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

        let items = self.output(&val["output"], incomplete)?;
        let mut refused = self.refused;
        let model = self
            .model
            .clone()
            .or_else(|| val["model"].as_str().map(|s| ModelId(s.into())))
            .map(|model| ModelRef {
                provider: self.provider.clone(),
                model,
            });
        let source = model.clone().map(|model| ReplaySource {
            scope: None,
            model,
            api: Some(self.api),
        });
        let model_bytes = model
            .as_ref()
            .map_or(0, |m| m.model.0.len() + m.provider.0.len());
        let mut parts = Vec::new();
        let mut budget = Budget::default();
        let mut ids = HashSet::new();
        let mut item_ids = HashSet::new();
        for (i, item) in items {
            let item_id = optional_str(item, "id")?.or_else(|| self.known_id(i));
            if let Some(id) = item_id
                && !item_ids.insert(id)
            {
                return Err(protocol("duplicate Responses output item ID"));
            }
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
                    let mut part = self.call_part(i, item)?;
                    if let Some(prev) = self.items.get(&i)
                        && (unfinished(prev) || self.call_part(i, prev)? != part)
                    {
                        return Err(protocol(
                            "Responses completed call disagrees with output_item.done",
                        ));
                    }
                    bound_call(&mut budget, item)?;
                    if let ContentPart::ToolCall { replay, .. } = &mut part
                        && let Some(id) = item_id.filter(|id| id.starts_with("fc_"))
                    {
                        let raw = field(item, "arguments")?;
                        budget.metadata(id.len() + raw.len() + model_bytes)?;
                        *replay = Some(ResponsesCall {
                            scope: None,
                            model: model.clone(),
                            api: Some(self.api),
                            id: id.into(),
                            status: ResponsesStatus::Completed,
                            arguments: raw.into(),
                        });
                    }
                    parts.push(part);
                }
                Some("message") | None => {
                    let content = objects(item, "content")?;
                    let meta = (!incomplete && !unfinished(item))
                        .then(|| self.message(i, item, &model))
                        .flatten();
                    let text = |budget: &mut Budget, s: &str, refusal| {
                        budget.add(1, s.len())?;
                        Ok(match &meta {
                            Some(meta) => {
                                budget.metadata(
                                    meta.id.len()
                                        + meta.phase.as_ref().map_or(0, String::len)
                                        + model_bytes,
                                )?;
                                ContentPart::ResponsesText {
                                    text: s.into(),
                                    refusal,
                                    replay: Some(meta.clone()),
                                }
                            }
                            None => ContentPart::Text(s.into()),
                        })
                    };
                    if !incomplete
                        && item.is_null()
                        && let Some(Slot::Reasoning { text, .. }) = self.slots.get(&i)
                        && !text.is_empty()
                    {
                        budget.add(1, text.len())?;
                        parts.push(ContentPart::Reasoning {
                            text: text.clone(),
                            sig: None,
                            source: source.clone(),
                        });
                    }
                    for part in content {
                        let s = match part["type"].as_str() {
                            Some("output_text") => field(part, "text")?,
                            Some("refusal") => {
                                refused = true;
                                field(part, "refusal")?
                            }
                            _ => continue,
                        };
                        parts.push(text(&mut budget, s, part["type"] == "refusal")?);
                    }
                    if let Some(Slot::Message { text: streamed, .. }) = self.slots.get(&i) {
                        for (_, part) in streamed.range(content.len() as u64..) {
                            parts.push(text(&mut budget, &part.text, part.refusal)?);
                        }
                    }
                }
                Some("reasoning") if !incomplete => {
                    let text = objects(item, "summary")?
                        .iter()
                        .filter_map(|v| v["text"].as_str())
                        .collect::<String>();
                    let text = match self.slots.get(&i) {
                        Some(Slot::Reasoning { text: streamed, .. }) if text.is_empty() => {
                            streamed.clone()
                        }
                        _ => text,
                    };
                    let payload = if optional_str(item, "encrypted_content")?.is_some() {
                        Some(item.clone())
                    } else if let Some(closed) = self.items.get(&i)
                        && let Some(id) = item["id"].as_str().filter(|id| !id.is_empty())
                        && closed["id"] == id
                        && closed["encrypted_content"].is_string()
                    {
                        let mut payload = item.clone();
                        payload["encrypted_content"] = closed["encrypted_content"].clone();
                        Some(payload)
                    } else {
                        None
                    };
                    let sig = payload.map(|payload| OpaqueSig {
                        provider: self.provider.clone(),
                        payload,
                    });
                    budget.add(1, text.len())?;
                    if let Some(sig) = &sig {
                        budget.metadata(serialized_len(&sig.payload)?)?;
                    }
                    budget.metadata(model_bytes)?;
                    parts.push(ContentPart::Reasoning {
                        text,
                        sig,
                        source: source.clone(),
                    });
                }
                _ => {}
            }
        }
        if !incomplete && !ids.is_empty() {
            if refused {
                return Err(protocol("Responses mixed a refusal with tool calls"));
            }
            stop = StopReason::ToolUse;
        }
        let usage = optional_object(val, "usage")?;
        let usage = if usage.is_null() {
            None
        } else {
            let details = optional_object(usage, "input_tokens_details")?;
            Some(Usage {
                input: optional_count(usage, "input_tokens")?.unwrap_or_default(),
                output: optional_count(usage, "output_tokens")?.unwrap_or_default(),
                cache_read: optional_count(details, "cached_tokens")?.unwrap_or_default(),
                cache_write: optional_count(details, "cache_write_tokens")?.unwrap_or_default(),
            })
        };
        Ok(Response {
            parts,
            stop,
            // An early identity constrains the stream, but only a terminal
            // snapshot with an ID can authorize a provider continuation.
            response_id: val["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .and(self.response_id.take()),
            usage,
        })
    }
}

fn unfinished(item: &Value) -> bool {
    item.get("status").is_some_and(|s| s != "completed")
}

pub(super) fn bound_item(budget: &mut Budget, item: &Value) -> Result<(), WireError> {
    let n = if item["type"] == "message" {
        objects(item, "content")?.len().max(1)
    } else {
        1
    };
    budget.add(n, serialized_len(item)?)
}

fn bound_call(budget: &mut Budget, item: &Value) -> Result<(), WireError> {
    let id = field(item, "call_id")?;
    let name = item["name"].as_str().unwrap_or_default();
    budget.metadata(id.len().saturating_add(name.len()))?;
    budget.add(1, optional_str(item, "arguments")?.map_or(0, str::len))
}
