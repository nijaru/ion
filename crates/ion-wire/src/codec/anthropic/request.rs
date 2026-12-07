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
