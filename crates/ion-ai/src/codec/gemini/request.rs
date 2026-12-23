use serde_json::{Value, json};

use super::{LOCAL_ID, major};
use crate::{
    ContentPart, Effort, ImageData, Message, Request, Role, WireError, WireFormat,
    codec::{
        ids::{IdFormat, Ids},
        replay,
    },
};

/// Restrict native masks to object parameters and portable function names.
pub fn maskable(tool: &crate::ToolSpec) -> bool {
    let name = tool.name.as_bytes();
    tool.schema["type"] == "object"
        && name.len() <= 64
        && name
            .first()
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && name
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    let model = super::model_id(&req.model.model.0);
    let version = major(model);
    let legacy = version.is_some_and(|v| v < 3);
    let required = version.is_some_and(|v| v >= 3)
        || super::unversioned_levels(model).is_some()
        || model.starts_with("claude-")
        || model.starts_with("gpt-oss-");
    let ids = (!legacy).then(|| Ids::new(&req.messages, IdFormat::Messages));
    let call_id = |index: usize, val: &mut Value, id: &str| {
        if let Some(ids) = &ids
            && (required || !id.starts_with(LOCAL_ID))
        {
            val["id"] = json!(ids.get(index, id));
        }
    };
    let mut sys: Vec<_> = req.system.iter().map(|s| json!({"text":s})).collect();
    let mut contents = Vec::new();
    let mut msgs = req.messages.iter().enumerate().peekable();
    while let Some((index, msg)) = msgs.next() {
        if msg.role == Role::System {
            sys.extend(msg.parts.iter().filter_map(|p| match p {
                ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => {
                    Some(json!({"text":s}))
                }
                _ => None,
            }));
            continue;
        }
        let mut images = Vec::new();
        let media = legacy.then_some(&mut images);
        let mut parts = Vec::new();
        encode_parts(&mut parts, msg, req, |v, id| call_id(index, v, id), media);
        if msg.role == Role::Tool {
            // Gemini validates parallel function responses as a single user turn.
            while let Some((index, msg)) = msgs.next_if(|(_, msg)| msg.role == Role::Tool) {
                let media = legacy.then_some(&mut images);
                encode_parts(&mut parts, msg, req, |v, id| call_id(index, v, id), media);
            }
        }
        if !parts.is_empty() {
            let role = if msg.role == Role::Assistant {
                "model"
            } else {
                "user"
            };
            contents.push(json!({"role":role,"parts":parts}));
        }
        if !images.is_empty() {
            contents.push(json!({"role":"user","parts":images}));
        }
    }
    let mut out = json!({
        "contents":contents,"generationConfig":{"maxOutputTokens":req.max_output}
    });
    if !sys.is_empty() {
        out["systemInstruction"] = json!({"parts":sys});
    }
    if let Some(e) = req.effort {
        if e == Effort::Max || (e == Effort::Off && !super::supports_off(model)) {
            return Err(WireError::InvalidRequest(format!(
                "Unsupported thinking level for {model}: {}",
                e.label()
            )));
        }
        let mut thinking = if legacy {
            let budget = match e {
                Effort::Off => 0,
                _ if !model.contains("2.5-pro") && !model.contains("2.5-flash") => -1,
                Effort::Minimal if model.contains("2.5-flash-lite") => 512,
                Effort::Minimal => 128,
                Effort::Low => 2048,
                Effort::Medium => 8192,
                Effort::High | Effort::XHigh if model.contains("2.5-pro") => 32768,
                Effort::High | Effort::XHigh | Effort::Max => 24576,
            };
            json!({"thinkingBudget":budget})
        } else {
            let levels = super::supported_efforts(model);
            let level = match e {
                Effort::Minimal if levels.contains(&Effort::Minimal) => "MINIMAL",
                Effort::Minimal | Effort::Low => "LOW",
                Effort::Max | Effort::Off => unreachable!(),
                Effort::Medium => "MEDIUM",
                Effort::XHigh if levels.contains(&e) => "XHIGH",
                Effort::High | Effort::XHigh => "HIGH",
            };
            json!({"thinkingLevel":level})
        };
        if e != Effort::Off {
            thinking["includeThoughts"] = json!(true);
        }
        out["generationConfig"]["thinkingConfig"] = thinking;
    }
    let declarations = if req.validated_tools {
        let specs = crate::codec::declarations(req)?;
        if specs.iter().any(|t| !maskable(t)) {
            return Err(WireError::InvalidRequest(
                "invalid validated function declaration".into(),
            ));
        }
        if !specs.is_empty() {
            // An empty allowlist means every function, not none.
            out["toolConfig"]["functionCallingConfig"] = if req.tools.is_empty() {
                json!({"mode":"NONE"})
            } else {
                let names: Vec<_> = req.tools.iter().map(|t| &t.name).collect();
                json!({"mode":"VALIDATED","allowedFunctionNames":names})
            };
        }
        specs
    } else {
        req.tools.iter().collect()
    };
    if !declarations.is_empty() {
        let tools: Vec<_> = declarations
            .into_iter()
            .map(|t| {
                json!({
                    "name":t.name,"description":t.description,"parametersJsonSchema":t.schema
                })
            })
            .collect();
        out["tools"] = json!([{"functionDeclarations":tools}]);
    }
    Ok(out)
}

fn inline(img: &ImageData) -> Value {
    json!({"inlineData":{"mimeType":img.media_type,"data":img.data_b64}})
}

fn encode_parts(
    out: &mut Vec<Value>,
    msg: &Message,
    req: &Request,
    call_id: impl Fn(&mut Value, &str),
    mut media: Option<&mut Vec<Value>>,
) {
    let mut attached = None;
    for part in &msg.parts {
        let sig = attached.take();
        let mut val = match part {
            ContentPart::Text(s) | ContentPart::ResponsesText { text: s, .. } => {
                let mut val = json!({"text":s});
                if let Some(("text", s)) = sig {
                    val["thoughtSignature"] = json!(s);
                } else if s.is_empty() {
                    continue;
                }
                val
            }
            ContentPart::Image(img) => inline(img),
            ContentPart::Reasoning { text, sig, .. }
                if replay(part, msg.role, &req.model, WireFormat::Gemini) =>
            {
                match sig {
                    Some(sig) => {
                        if let (Some(target), Some(s)) = (
                            sig.payload["target"].as_str(),
                            sig.payload["thoughtSignature"].as_str(),
                        ) {
                            attached = Some((target, s));
                            continue;
                        }
                        if sig.payload["thought"] == true && sig.payload["inlineData"].is_object() {
                            out.push(sig.payload.clone());
                            continue;
                        }
                        let Some(s) = sig.payload.as_str().filter(|s| !s.is_empty()) else {
                            continue;
                        };
                        json!({"thought":true,"text":text,"thoughtSignature":s})
                    }
                    None if !text.trim().is_empty() => json!({"thought":true,"text":text}),
                    None => continue,
                }
            }
            ContentPart::Reasoning { .. } => continue,
            ContentPart::ToolCall { id, name, args, .. } => {
                let mut call = json!({"name":name,"args":args});
                call_id(&mut call, id);
                let mut val = json!({"functionCall":call});
                if let Some((target, s)) = sig
                    && target == id
                {
                    val["thoughtSignature"] = json!(s);
                }
                val
            }
            ContentPart::ToolResult {
                call_id: id,
                name,
                text,
                images,
                is_error,
            } => {
                let text = if text.trim().is_empty() && !images.is_empty() {
                    "(see attached image)"
                } else {
                    text
                };
                let response = if *is_error {
                    json!({"error":text})
                } else {
                    json!({"output":text})
                };
                let mut result = json!({"name":name,"response":response});
                call_id(&mut result, id);
                if let Some(media) = media.as_deref_mut() {
                    // Legacy Gemini omits call IDs and moves all images to a
                    // separate turn. Number results across the entire batch.
                    if !images.is_empty() {
                        media.push(
                            json!({"text": format!("Images from tool result {}:", out.len() + 1)}),
                        );
                        media.extend(images.iter().map(inline));
                    }
                } else if !images.is_empty() {
                    result["parts"] = json!(images.iter().map(inline).collect::<Vec<_>>());
                }
                json!({"functionResponse":result})
            }
        };
        if let (ContentPart::Image(_), Some(("image", sig))) = (part, sig) {
            val["thoughtSignature"] = json!(sig);
        }
        out.push(val);
    }
}
