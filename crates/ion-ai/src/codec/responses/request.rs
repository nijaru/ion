mod settings;
mod tools;

use serde_json::{Value, json};

use crate::codec::{
    ids::{IdFormat, Ids},
    *,
};
use crate::{CacheRetention, Request, prefix_hash_of};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    encode(req, req.store_responses, req.continuation.as_ref())
}

#[cfg(feature = "http")]
pub(crate) fn encode_full(req: &Request) -> Result<Value, WireError> {
    encode(req, req.store_responses, None)
}

#[cfg(feature = "http")]
pub(crate) fn encode_stateless(req: &Request) -> Result<Value, WireError> {
    encode(req, false, None)
}

#[cfg(feature = "http")]
pub(crate) fn encode_compact(req: &Request) -> Result<Value, WireError> {
    // Standalone compaction accepts the full conversation, never a delta
    // anchored to a stored response. Configuration edits require a separate
    // restore step; the runtime chooses portable compaction for those turns.
    let mut body = encode_full(req)?;
    if body["input"].as_array().is_some_and(|items| {
        items.iter().any(|i| {
            matches!(
                i["type"].as_str(),
                Some("configuration_update" | "additional_tools")
            )
        })
    }) || body.get("tool_choice").is_some()
    {
        return Err(WireError::InvalidRequest(
            "unsupported compact configuration".into(),
        ));
    }
    if let Some(obj) = body.as_object_mut() {
        obj.retain(|k, _| {
            matches!(
                k.as_str(),
                "model"
                    | "input"
                    | "tools"
                    | "instructions"
                    | "reasoning"
                    | "prompt_cache_key"
                    | "prompt_cache_retention"
            )
        });
    }
    Ok(body)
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
    let mut prefix = Vec::new();
    if gpt_version(&req.model.model.0) >= Some((6, 2)) {
        // Newer Codex models append top-level instructions after the cacheable input.
        if !instructions.is_empty() {
            prefix.push((0, json!({"role":"developer","content":instructions})));
        }
    } else if instructions.is_empty() {
        out["instructions"] = json!("You are a helpful assistant.");
    } else {
        out["instructions"] = json!(instructions);
    }
    out["include"] = json!(["reasoning.encrypted_content"]);
    out["tool_choice"] = json!("auto");
    out["parallel_tool_calls"] = json!(true);
    let level = match req.effort {
        Some(Effort::Minimal) => Some(Effort::Low),
        level => level,
    };
    reasoning(&mut out, &req.model.model.0, level);
    let ids = Ids::new(&req.messages, IdFormat::Responses);
    out["input"] = json!(input(req, WireFormat::CodexResponses, 0, &ids, prefix));
    out
}

fn encode(
    req: &Request,
    store: bool,
    continuation: Option<&crate::Continuation>,
) -> Result<Value, WireError> {
    let mut changes = Vec::new();
    let mut out = tools::encode(req, &mut changes)?;
    if req.cache_retention == CacheRetention::Long {
        out["prompt_cache_retention"] = json!("24h");
    }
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
    out["store"] = json!(store);
    if let Some(c) = continuation.filter(|_| store)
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
    if let Some(crate::NativeSummary::Window(window)) = &req.native_summary {
        if window.source.model != req.model
            || !window.valid()
            || window.envelope != req.envelope_hash()
            || !req.messages.first().is_some_and(|m| {
                m.role == Role::User
                    && m.parts
                        .first()
                        .and_then(ContentPart::text)
                        .is_some_and(|s| s.starts_with(crate::SignedSummary::PREFIX))
            })
        {
            return Err(WireError::InvalidRequest(
                "mismatched Responses checkpoint".into(),
            ));
        }
        if start == 0 {
            // The returned window already covers the original developer
            // instructions and the entire settled prefix. Keep host pins.
            let mut items = window.output.to_vec();
            for pin in req.messages[0]
                .parts
                .iter()
                .skip(1)
                .filter_map(ContentPart::text)
            {
                items.push(json!({"role":"user","content":pin}));
            }
            items.extend(input(req, WireFormat::Responses, 1, &ids, changes));
            out["input"] = Value::Array(items);
            return Ok(out);
        }
    }
    out["input"] = Value::Array(input(req, WireFormat::Responses, start, &ids, changes));
    Ok(out)
}

fn gpt_version(model: &str) -> Option<(u32, u32)> {
    let name = model.rsplit('/').next()?.strip_prefix("gpt-")?;
    let version = name.split('-').next()?;
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    Some((major.parse().ok()?, minor.parse().ok()?))
}

pub fn requires_reasoning(model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model);
    [
        "gpt-5.6-cyber",
        "gpt-6-astra",
        "gpt-6-cyber",
        "gpt-6.1-sol",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.3-astra",
    ]
    .iter()
    .any(|id| {
        name == *id
            || name
                .strip_prefix(id)
                .is_some_and(|suffix| suffix.starts_with('-'))
    })
}

pub fn supports_off(model: &str) -> bool {
    !requires_reasoning(model)
        && matches!(gpt_version(model), Some((5, 1..) | (6, 0..=1)))
        && !model
            .split('-')
            .any(|s| matches!(s, "pro" | "codex" | "chat"))
}

fn reasoning(out: &mut Value, model: &str, level: Option<Effort>) {
    let Some(e) = level else { return };
    if e != Effort::Off {
        out["reasoning"] = json!({"effort": effort(e), "summary": "auto"});
    } else if supports_off(model) {
        out["reasoning"] = json!({"effort":"none"});
    }
}

fn body<'a>(req: &Request, tools: impl IntoIterator<Item = &'a crate::ToolSpec>) -> Value {
    let mut out = json!({
        "model": req.model.model.0, "store": false, "stream": true,
        "max_output_tokens": req.max_output.max(16),
    });
    if req.cache_retention != CacheRetention::None
        && let Some(id) = &req.session_id
    {
        out["prompt_cache_key"] = json!(id.chars().take(64).collect::<String>());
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
    for (index, msg) in req.messages.iter().enumerate().skip(start) {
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
                    let call_id = ids.get(index, id);
                    if let Some(meta) = meta.as_ref().filter(|meta| {
                        replay(part, msg.role, &req.model, api)
                            && call_id == id
                            && serde_json::from_str::<Value>(&meta.arguments)
                                .is_ok_and(|native| native == *args)
                    }) {
                        json!({"type":"function_call", "id":meta.id, "call_id":call_id, "name":name, "arguments":meta.arguments, "status":meta.status})
                    } else {
                        json!({"type":"function_call","call_id":call_id,"name":name,"arguments":args.to_string()})
                    }
                }
                ContentPart::ToolResult {
                    call_id,
                    text,
                    images,
                    is_error,
                    ..
                } => {
                    let text = tool_text(text, *is_error);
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
                    json!({"type":"function_call_output","call_id":ids.get(index, call_id),"output":output})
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
