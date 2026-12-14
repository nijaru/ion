mod settings;
mod tools;

use serde_json::{Value, json};

use crate::codec::{
    ids::{IdFormat, Ids},
    *,
};
use crate::{CacheRetention, Request, prefix_hash_of};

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
