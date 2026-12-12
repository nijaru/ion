use serde_json::{Value, json};

use crate::{
    ContentPart, Effort, ImageData, Request, Role, WireError, WireFormat,
    codec::{
        effort,
        ids::{IdFormat, Ids},
        replay,
    },
};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    let mut sys: Vec<_> = req
        .system
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| text(s))
        .collect();
    let ids = Ids::new(&req.messages, IdFormat::Messages);
    let mut msgs: Vec<(&str, Vec<Value>)> = Vec::new();
    let mut media = Vec::new();
    let mut current: Vec<_> = req.inactive_tools.iter().map(|t| t.name.clone()).collect();
    current.sort_unstable();
    let history = req.tool_history.as_deref().unwrap_or_default();
    let initial = history.first().map_or(&current, |p| &p.disabled);
    let tools = declarations(req, initial, history)?;
    let mut offered = initial;
    let mut periods = history.iter().peekable();
    let mut answers = 0;
    for msg in &req.messages {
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
        if msg.role != Role::Tool
            && let Some((_, prev)) = msgs.last_mut()
        {
            prev.append(&mut media);
        }
        let parts: Vec<_> = msg
            .parts
            .iter()
            .filter_map(|part| encode_part(part, msg.role, req, &ids, &mut media))
            .collect();
        if msg.role == Role::Assistant {
            answers += 1;
            if !parts.is_empty() {
                let disabled = periods.peek().map_or(&current, |p| &p.disabled);
                change_tools(&mut msgs, offered, disabled)?;
                offered = disabled;
            }
            if periods.next_if(|p| p.through == answers).is_some()
                && periods.peek().is_some_and(|p| p.through <= answers)
            {
                return Err(WireError::InvalidRequest("unordered tool history".into()));
            }
        }
        if parts.is_empty() {
            continue;
        }
        if msg.role == Role::Assistant {
            msgs.push(("assistant", parts));
        } else if let Some(("user", prev)) = msgs.last_mut() {
            prev.extend(parts);
        } else {
            msgs.push(("user", parts));
        }
    }
    if let Some((_, parts)) = msgs.last_mut() {
        parts.append(&mut media);
    }
    if periods.next().is_some() {
        return Err(WireError::InvalidRequest(
            "tool history exceeds conversation".into(),
        ));
    }
    change_tools(&mut msgs, offered, &current)?;
    for (_, parts) in msgs
        .iter_mut()
        .rev()
        .filter(|(role, _)| *role == "user")
        .take(2)
    {
        if let Some(block) = parts.last_mut() {
            cache(block);
        }
    }
    let msgs: Vec<_> = msgs
        .into_iter()
        .map(|(role, content)| json!({"role":role,"content":content}))
        .collect();
    let mut out = json!({"model":req.model.model.0,"max_tokens":req.max_output,"stream":true,"messages":msgs});
    if let Some(level) = req.effort
        && let Some(level) = adaptive_effort(&req.model.model.0, level)
    {
        out["thinking"] = json!({"type":"adaptive"});
        out["output_config"] = json!({"effort":level});
    }
    if let Some(block) = sys.last_mut() {
        cache(block);
        out["system"] = json!(sys);
    }
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
    }
    Ok(out)
}

fn declarations(
    req: &Request,
    initial: &[String],
    history: &[crate::ToolPeriod],
) -> Result<Vec<Value>, WireError> {
    let mut specs: Vec<_> = req.tools.iter().chain(&req.inactive_tools).collect();
    if req.tool_history.is_some() || !req.inactive_tools.is_empty() {
        specs.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        if specs.windows(2).any(|w| w[0].name == w[1].name)
            || history.iter().any(|p| {
                p.disabled.windows(2).any(|w| w[0] >= w[1])
                    || p.disabled
                        .iter()
                        .any(|name| specs.binary_search_by(|t| t.name.cmp(name)).is_err())
            })
        {
            return Err(WireError::InvalidRequest(
                "invalid inline tool reference".into(),
            ));
        }
    }
    let mut tools: Vec<_> = specs
        .iter()
        .map(|t| {
            let mut tool =
                json!({"name":t.name,"description":t.description,"input_schema":t.schema});
            if initial.contains(&t.name) {
                tool["defer_loading"] = json!(true);
            }
            tool
        })
        .collect();
    if req.tool_history.is_some() && initial.is_empty() && !tools.is_empty() {
        // Without a deferred declaration Anthropic adds hidden scaffolding
        // only on the first change, invalidating the earlier prefix.
        let mut n = 0;
        let mut name = "__ion_deferred".to_owned();
        while specs.binary_search_by(|t| t.name.cmp(&name)).is_ok() {
            n += 1;
            name = format!("__ion_deferred_{n}");
        }
        tools.push(json!({"name":name, "defer_loading":true,
            "input_schema":{"type":"object","properties":{}}}));
    }
    Ok(tools)
}

fn change_tools(
    msgs: &mut Vec<(&str, Vec<Value>)>,
    old: &[String],
    new: &[String],
) -> Result<(), WireError> {
    if old == new {
        return Ok(());
    }
    if !matches!(msgs.last(), Some(("user", _))) {
        return Err(WireError::InvalidRequest(
            "inline tool change requires user input or tool results".into(),
        ));
    }
    let mut blocks = Vec::new();
    for (kind, names, except) in [("tool_removal", new, old), ("tool_addition", old, new)] {
        for name in names.iter().filter(|name| !except.contains(name)) {
            blocks.push(json!({"type":kind,"tool":{"type":"tool_reference","name":name}}));
        }
    }
    msgs.push(("system", blocks));
    Ok(())
}

fn adaptive_effort(model: &str, level: Effort) -> Option<&'static str> {
    let (_, model) = model.split_once("claude-")?;
    let mut fields = model.split(['-', '.']);
    let family = fields.next()?;
    let major: u32 = fields.next()?.parse().ok()?;
    let minor: u32 = fields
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

fn cache(block: &mut Value) {
    block["cache_control"] = json!({"type":"ephemeral"});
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
    media: &mut Vec<Value>,
) -> Option<Value> {
    Some(match part {
        ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } if !s.is_empty() => {
            text(s)
        }
        ContentPart::Text(_) | ContentPart::ResponsesText { .. } => return None,
        ContentPart::Image(img) => image(img),
        ContentPart::Reasoning { text: s, sig, .. } => match sig {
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
            json!({"type":"tool_use","id":ids.get(id),"name":name,"input":args})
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
                    ids.get(call_id)
                )));
                media.extend(images.iter().map(image));
            } else {
                content.extend(images.iter().map(image));
            }
            json!({"type":"tool_result","tool_use_id":ids.get(call_id),"content":content,"is_error":is_error})
        }
    })
}
