use std::collections::{BTreeSet, HashSet};

use super::*;
use crate::{OpaqueSig, ReplaySource, ResponsesCall, ResponsesStatus, StopReason, Usage};

impl ResponsesDecoder {
    fn call_part(&self, i: u64, item: &Value) -> Result<ContentPart, WireError> {
        let id = field(item, "call_id")?;
        let name = field(item, "name")?;
        let raw = field(item, "arguments")?;
        if let Some(call) = self.calls.get(&i) {
            call.check_item(item)?;
            if call.id != id
                || call.name != name
                || ((call.args_done || !call.raw.is_empty()) && call.raw != raw)
            {
                return Err(protocol("Responses call changed at completion"));
            }
        }
        tool(id, name, args(raw)?)
    }

    fn message(&self, i: u64, item: &Value, model: &Option<ModelRef>) -> Option<ResponsesMessage> {
        let done = self.items.get(&i).filter(|item| item["type"] == "message");
        let added = self.messages.get(&i);
        let get = |key| item[key].as_str().or_else(|| done?.get(key)?.as_str());
        let id = get("id").or_else(|| added?.0.as_deref())?;
        let phase = get("phase").or_else(|| added?.1.as_deref());
        Some(ResponsesMessage {
            scope: None,
            model: model.clone(),
            api: Some(self.api),
            id: id.into(),
            status: ResponsesStatus::Completed,
            phase: phase.map(str::to_owned),
        })
    }

    pub(super) fn done(&self, val: &Value) -> Result<Response, WireError> {
        match val.get("status") {
            Some(s) if s == "completed" => self.complete(val, false),
            Some(s) if s == "incomplete" => self.complete(val, true),
            Some(s) if s == "failed" => Err(provider_error(&val["error"])),
            Some(_) => Err(protocol("unsuccessful Responses response.done status")),
            None if !val["error"].is_null() => Err(provider_error(&val["error"])),
            None => self.complete(val, !val["incomplete_details"].is_null()),
        }
    }

    pub(super) fn complete(&self, val: &Value, incomplete: bool) -> Result<Response, WireError> {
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
            let mut budget = Budget::default();
            for item in out {
                bound_item(&mut budget, item)?;
            }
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
                    let mut part = self.call_part(i, item)?;
                    if let Some(prev) = self.items.get(&i)
                        && (prev["type"] != "function_call"
                            || (prev.get("id").is_some()
                                && item.get("id").is_some()
                                && prev["id"] != item["id"])
                            || unfinished(prev)
                            || self.call_part(i, prev)? != part)
                    {
                        return Err(protocol(
                            "Responses completed call disagrees with output_item.done",
                        ));
                    }
                    bound_call(&mut budget, item)?;
                    let item_id = item["id"]
                        .as_str()
                        .or_else(|| self.items.get(&i)?.get("id")?.as_str())
                        .or_else(|| self.calls.get(&i)?.item_id.as_deref());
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
                    let content = array(&item["content"]);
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
                        && let Some(text) = self.reasoning.get(&i)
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
                            Some("refusal") => field(part, "refusal")?,
                            _ => continue,
                        };
                        parts.push(text(&mut budget, s, part["type"] == "refusal")?);
                    }
                    for (_, s) in self.text.range((i, content.len() as u64)..=(i, u64::MAX)) {
                        parts.push(text(&mut budget, s, false)?);
                    }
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

pub(super) fn bound_item(budget: &mut Budget, item: &Value) -> Result<(), WireError> {
    let n = if item["type"] == "message" {
        array(&item["content"]).len().max(1)
    } else {
        1
    };
    budget.add(n, serialized_len(item)?)
}

fn bound_call(budget: &mut Budget, item: &Value) -> Result<(), WireError> {
    let id = field(item, "call_id")?;
    let name = item["name"].as_str().unwrap_or_default();
    budget.metadata(id.len().saturating_add(name.len()))?;
    budget.add(1, item["arguments"].as_str().map_or(0, str::len))
}
