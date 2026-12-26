use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{
    CacheRetention, ContentPart, Effort, ImageData, Request, Role, WireError, WireFormat,
    codec::{
        effort,
        ids::{IdFormat, Ids},
        replay,
    },
};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    let system = req
        .settings_history
        .as_ref()
        .and_then(|h| h.systems.first())
        .map_or(&req.system, |(_, s)| s);
    let mut sys: Vec<_> = system
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| text(s))
        .collect();
    let ids = Ids::new(&req.messages, IdFormat::Messages);
    let mut msgs = Vec::new();
    let mut user = Vec::new();
    let mut media = Vec::new();
    let mut changes = BTreeMap::new();
    let tools = declarations(req, &mut changes)?;
    settings(req, &mut changes)?;
    let mut answers = 0;
    for (index, msg) in req.messages.iter().enumerate() {
        if msg.role == Role::System {
            sys.extend(
                msg.parts
                    .iter()
                    .filter_map(ContentPart::text)
                    .filter(|s| !s.is_empty())
                    .map(text),
            );
            continue;
        }
        if msg.role != Role::Tool {
            user.append(&mut media);
        }
        let mut parts: Vec<_> = msg
            .parts
            .iter()
            .filter_map(|part| encode_part(part, msg.role, req, &ids, index, &mut media))
            .collect();
        if index == 0
            && let Some(crate::NativeSummary::Signed(summary)) = &req.native_summary
        {
            // Replace only the portable summary, not the host's file evidence,
            // execution notes or pins that follow it.
            let suffix = parts
                .first()
                .and_then(|p| p["text"].as_str())
                .and_then(|s| s.strip_prefix(crate::SignedSummary::PREFIX))
                .and_then(|s| s.strip_prefix(&summary.content))
                .filter(|_| {
                    msg.role == Role::User
                        && summary.proof.source.api == Some(WireFormat::Anthropic)
                        && summary.proof.source.model == req.model
                        && summary.proof.source.scope.is_some()
                        && !summary.content.is_empty()
                        && !summary.proof.signature.is_empty()
                })
                .ok_or_else(|| WireError::InvalidRequest("mismatched compaction block".into()))?;
            let extra = (!suffix.is_empty()).then(|| text(suffix));
            parts[0] = json!({"type":"compaction","content":summary.content,"signature":summary.proof.signature});
            if let Some(extra) = extra {
                parts.insert(1, extra);
            }
        }
        if msg.role == Role::Assistant {
            if !parts.is_empty() {
                boundary(&mut msgs, &mut user, &mut changes, answers)?;
                msgs.push(json!({"role":"assistant","content":parts}));
            }
            answers += 1;
        } else {
            user.extend(parts);
        }
    }
    user.append(&mut media);
    boundary(&mut msgs, &mut user, &mut changes, answers)?;
    if !changes.is_empty() {
        return Err(WireError::InvalidRequest(
            "inline history exceeds conversation".into(),
        ));
    }
    for msg in msgs
        .iter_mut()
        .rev()
        .filter(|m| m["role"] == "user")
        .take(2)
    {
        if let Some(block) = msg["content"]
            .as_array_mut()
            .and_then(|parts| parts.last_mut())
            .filter(|part| part["type"] != "compaction")
        {
            cache(block, req.cache_retention);
        }
    }
    let mut out = json!({"model":req.model.model.0,"max_tokens":req.max_output,"stream":true,"messages":msgs});
    let initial_effort = req
        .settings_history
        .as_ref()
        .filter(|_| inline_effort(req))
        .and_then(|h| h.efforts.first())
        .map_or(req.effort, |(_, e)| *e);
    if initial_effort == Some(Effort::Off) {
        if !supports_off(&req.model.model.0) {
            return Err(WireError::InvalidRequest(
                "This model requires thinking".into(),
            ));
        }
        out["thinking"] = json!({"type":"disabled"});
    } else if let Some(level) = initial_effort {
        let model = &req.model.model.0;
        if let Some(level) = adaptive_effort(model, level) {
            out["thinking"] = json!({"type":"adaptive"});
            out["output_config"] = json!({"effort":level});
        } else if let Some(budget) = thinking_budget(model, level) {
            // Thinking and the visible answer share Anthropic's output limit.
            out["max_tokens"] = json!(req.max_output.max(budget + 1024));
            out["thinking"] = json!({"type":"enabled","budget_tokens":budget});
        }
    }
    if let Some(block) = sys.last_mut() {
        cache(block, req.cache_retention);
        out["system"] = json!(sys);
    }
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
    }
    Ok(out)
}

fn definition(t: &crate::ToolSpec) -> Value {
    json!({"name":t.name,"description":t.description,"input_schema":t.schema})
}

fn declarations(
    req: &Request,
    changes: &mut BTreeMap<usize, Change>,
) -> Result<Vec<Value>, WireError> {
    if req.tool_history.is_none() && req.inactive_tools.is_empty() {
        return Ok(req.tools.iter().map(definition).collect());
    }
    let mut specs: BTreeMap<_, _> = crate::codec::declarations(req)?
        .into_iter()
        .map(|t| (t.name.as_str(), t))
        .collect();
    let mut current: Vec<_> = req.inactive_tools.iter().map(|t| t.name.clone()).collect();
    current.sort_unstable();
    let mut disabled = &current;
    let mut offers = Vec::new();
    let mut end = usize::MAX;
    for period in req.tool_history.iter().flatten().rev() {
        // Only names touched by the delta can change visibility or schema.
        let affected: BTreeMap<_, _> = period
            .added
            .iter()
            .chain(period.previous.iter().map(|t| &t.name))
            .chain(disabled)
            .chain(&period.disabled)
            .map(|name| {
                (
                    name,
                    specs
                        .get(name.as_str())
                        .copied()
                        .filter(|_| disabled.binary_search(name).is_err()),
                )
            })
            .collect();
        period.rewind(&mut specs, end)?;
        end = period.through;
        let blocks = &mut changes.entry(end).or_default().blocks;
        let mut added = Vec::new();
        for (name, next) in affected {
            let previous = specs
                .get(name.as_str())
                .copied()
                .filter(|_| period.disabled.binary_search(name).is_err());
            if previous != next {
                if let Some(t) = next {
                    added.push(t);
                } else {
                    blocks.push(removal(name));
                }
            }
        }
        offers.push((end, added));
        disabled = &period.disabled;
    }
    if specs.len() == disabled.len() {
        return Err(WireError::InvalidRequest(
            "inline tools require an active initial declaration".into(),
        ));
    }
    let mut tools: Vec<_> = specs
        .values()
        .map(|t| {
            let mut tool = definition(t);
            if disabled.contains(&t.name) {
                tool["defer_loading"] = json!(true);
            }
            tool
        })
        .collect();
    if req.tool_history.is_some() && disabled.is_empty() && !tools.is_empty() {
        // Without a deferred declaration Anthropic adds hidden scaffolding
        // only on the first change, invalidating the earlier prefix.
        let mut n = 0;
        let mut name = "__ion_deferred".to_owned();
        while specs.contains_key(name.as_str()) {
            n += 1;
            name = format!("__ion_deferred_{n}");
        }
        tools.push(json!({"name":name, "defer_loading":true,
            "input_schema":{"type":"object","properties":{}}}));
    }
    // A replacement while disabled was never sent. Only reference a schema
    // that was actually declared in the prefix, not the latest local one.
    for (through, added) in offers.into_iter().rev() {
        let blocks = &mut changes.entry(through).or_default().blocks;
        for t in added {
            let name = t.name.as_str();
            let tool = if specs.insert(name, t) == Some(t) {
                json!({"type":"tool_reference","name":name})
            } else {
                json!({"type":"tool_definition","definition":definition(t)})
            };
            blocks.push(json!({"type":"tool_addition","tool":tool}));
        }
    }
    Ok(tools)
}

fn removal(name: &str) -> Value {
    json!({"type":"tool_removal","tool":{"type":"tool_reference","name":name}})
}

fn strip_date(model: &str) -> &str {
    model
        .rsplit_once('-')
        .filter(|(_, tail)| tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()))
        .map_or(model, |(base, _)| base)
}

#[cfg(feature = "http")]
pub(crate) fn supports_inline_tools(model: &str) -> bool {
    let model = strip_date(model);
    supports_inline_effort(model)
        || matches!(
            model,
            "claude-opus-4-8" | "claude-fable-5" | "claude-mythos-5"
        )
}

fn supports_inline_effort(model: &str) -> bool {
    matches!(
        model,
        "claude-opus-5"
            | "claude-opus-5-5"
            | "claude-opus-5-6"
            | "claude-sonnet-5-5"
            | "claude-sonnet-5-6"
            | "claude-haiku-5-5"
            | "claude-fable-5-1"
            | "claude-fable-5-2"
            | "claude-mythos-5-1"
            | "claude-mythos-5-2"
    )
}

pub(crate) fn inline_effort(req: &Request) -> bool {
    req.settings_history
        .as_ref()
        .is_some_and(|h| h.efforts.iter().all(|(_, e)| *e != Some(Effort::Off)))
        && req.effort.is_some_and(|e| e != Effort::Off)
        && supports_inline_effort(strip_date(&req.model.model.0))
}

#[derive(Default)]
struct Change {
    blocks: Vec<Value>,
    effort: Option<&'static str>,
}

fn settings(req: &Request, changes: &mut BTreeMap<usize, Change>) -> Result<(), WireError> {
    let invalid = || WireError::InvalidRequest("invalid inline history".into());
    if let Some(history) = &req.settings_history {
        for (through, next) in crate::codec::periods(&history.systems, &req.system)?.skip(1) {
            changes
                .entry(through)
                .or_default()
                .blocks
                .push(text(&format!(
                    "Replace the previous system instructions in full with the following:\n\n{}",
                    next.join("\n\n")
                )));
        }
        if inline_effort(req) {
            for (through, &next) in crate::codec::periods(&history.efforts, &req.effort)? {
                let level = adaptive_effort(&req.model.model.0, next.ok_or_else(invalid)?)
                    .ok_or_else(invalid)?;
                if through != 0 {
                    changes.entry(through).or_default().effort = Some(level);
                }
            }
        }
    }
    Ok(())
}

fn boundary(
    msgs: &mut Vec<Value>,
    user: &mut Vec<Value>,
    changes: &mut BTreeMap<usize, Change>,
    answers: usize,
) -> Result<(), WireError> {
    if !user.is_empty() {
        msgs.push(json!({"role":"user","content":std::mem::take(user)}));
    }
    // Empty assistant messages have no wire representation. Delay their
    // updates to the next actual answer, never splitting a tool-result batch.
    while changes
        .first_key_value()
        .is_some_and(|(end, _)| *end <= answers)
    {
        let Some((_, change)) = changes.pop_first() else {
            break;
        };
        if !change.blocks.is_empty() {
            if !msgs
                .last()
                .is_some_and(|m| m["role"] == "user" || m["role"] == "system")
            {
                return Err(WireError::InvalidRequest(
                    "inline change requires user input or tool results".into(),
                ));
            }
            msgs.push(json!({"role":"system","content":change.blocks}));
        }
        if let Some(level) = change.effort {
            msgs.push(json!({"role":"system","content":[],"output_config":{"effort":level}}));
        }
    }
    Ok(())
}

fn model_name(model: &str) -> &str {
    strip_date(model.rsplit('/').next().unwrap_or(model))
}

pub fn supports_off(model: &str) -> bool {
    !matches!(
        model_name(model),
        "claude-fable-5"
            | "claude-fable-5-1"
            | "claude-fable-5-2"
            | "claude-opus-5-5"
            | "claude-opus-5-6"
            | "claude-sonnet-5-5"
            | "claude-sonnet-5-6"
    )
}

pub fn supported_efforts(model: &str) -> &'static [Effort] {
    let name = model_name(model);
    if matches!(name, "claude-opus-4-6" | "claude-sonnet-4-6") {
        &[Effort::Low, Effort::Medium, Effort::High, Effort::Max]
    } else if matches!(
        name,
        "claude-opus-4-7"
            | "claude-opus-4-8"
            | "claude-opus-5"
            | "claude-opus-5-5"
            | "claude-opus-5-6"
            | "claude-sonnet-5"
            | "claude-sonnet-5-5"
            | "claude-sonnet-5-6"
            | "claude-haiku-5-5"
            | "claude-fable-5"
            | "claude-fable-5-1"
            | "claude-fable-5-2"
    ) {
        &Effort::ALL[1..]
    } else if adaptive_effort(model, Effort::Low).is_some() {
        &Effort::STANDARD[1..]
    } else if thinking_budget(model, Effort::Low).is_some() {
        // High and XHigh map to the same fixed budget. Offer it only once.
        &Effort::ALL[..4]
    } else {
        &[]
    }
}

fn thinking_budget(model: &str, level: Effort) -> Option<u32> {
    let (_, name) = model.split_once("claude-")?;
    if ![
        "3-7-sonnet",
        "3.7-sonnet",
        "sonnet-4",
        "opus-4",
        "haiku-4-5",
        "haiku-4.5",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
    {
        return None;
    }
    Some(match level {
        Effort::Minimal => 1024,
        Effort::Low => 2048,
        Effort::Medium => 8192,
        Effort::High | Effort::XHigh | Effort::Max => 16384,
        Effort::Off => return None,
    })
}

fn adaptive_effort(model: &str, level: Effort) -> Option<&'static str> {
    let (_, model) = model.split_once("claude-")?;
    let mut fields = model.split(['-', '.']);
    let family = fields.next()?;
    // Older names put the version before the family (claude-3-7-sonnet).
    if family.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let major: u32 = fields.next()?.parse().ok()?;
    // A date suffix on an unversioned minor is not a version number.
    let minor: u8 = fields
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or_default();
    if !(major >= 5 || major == 4 && minor >= 6) {
        return None;
    }
    Some(match level {
        Effort::XHigh if family == "opus" && minor >= 7 || major >= 5 => "xhigh",
        Effort::XHigh => "max",
        Effort::Minimal => "low",
        _ => effort(level),
    })
}

fn cache(block: &mut Value, retention: CacheRetention) {
    block["cache_control"] = match retention {
        CacheRetention::None => return,
        CacheRetention::Short => json!({"type":"ephemeral"}),
        CacheRetention::Long => json!({"type":"ephemeral", "ttl":"1h"}),
    };
}

fn text(s: &str) -> Value {
    json!({"type":"text","text":s})
}

fn image(img: &ImageData) -> Value {
    json!({"type":"image","source":{"type":"base64","media_type":img.media_type,"data":img.data_b64}})
}

fn encode_part(
    part: &ContentPart,
    role: Role,
    req: &Request,
    ids: &Ids<'_>,
    index: usize,
    media: &mut Vec<Value>,
) -> Option<Value> {
    Some(match part {
        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } if !s.is_empty() => {
            text(s)
        }
        ContentPart::Text(_) | ContentPart::ResponsesText { .. } => return None,
        ContentPart::Image(img) => image(img),
        ContentPart::Reasoning { text: s, sig, .. } => match sig {
            None if !s.is_empty() && replay(part, role, &req.model, WireFormat::Anthropic) => {
                text(s)
            }
            Some(sig) if replay(part, role, &req.model, WireFormat::Anthropic) => {
                if let Some(sig) = sig.payload.as_str().filter(|s| !s.is_empty()) {
                    json!({"type":"thinking","thinking":s,"signature":sig})
                } else if sig.payload["type"] == "redacted_thinking" {
                    sig.payload.clone()
                } else {
                    return None;
                }
            }
            _ => return None,
        },
        ContentPart::ToolCall { id, name, args, .. } => {
            json!({"type":"tool_use","id":ids.get(index, id),"name":name,"input":args})
        }
        ContentPart::ToolResult {
            call_id,
            text: s,
            images,
            is_error,
            ..
        } => {
            let mut content = Vec::new();
            if !s.is_empty() {
                content.push(text(s));
            } else if images.is_empty() {
                content.push(text("(no output)"));
            }
            if *is_error && !images.is_empty() {
                // Anthropic rejects images inside error results and requires the results of a batch first.
                content.push(text("(image attached after the tool results)"));
                media.push(text(&format!(
                    "Images from failed tool call {}:",
                    ids.get(index, call_id)
                )));
                media.extend(images.iter().map(image));
            } else {
                content.extend(images.iter().map(image));
            }
            json!({"type":"tool_result","tool_use_id":ids.get(index, call_id),"content":content,"is_error":is_error})
        }
    })
}
