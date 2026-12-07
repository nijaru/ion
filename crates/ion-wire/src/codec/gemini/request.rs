use serde_json::{Value, json};

use super::{LOCAL_ID, gemini_25};
use crate::{
    ContentPart, Effort, ImageData, Message, Request, Role, WireError, WireFormat,
    codec::{
        ids::{IdFormat, Ids},
        replay,
    },
};

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    let ids = Ids::new(&req.messages, IdFormat::Messages);
    let legacy = gemini_25(&req.model.model.0);
    let mut sys: Vec<_> = req.system.iter().map(|s| json!({"text":s})).collect();
    let mut contents = Vec::new();
    let mut msgs = req.messages.iter().peekable();
    while let Some(msg) = msgs.next() {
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
        let mut parts = encode_parts(msg, req, &ids, media);
        if msg.role == Role::Tool {
            // Gemini validates parallel function responses as a single user turn.
            while let Some(msg) = msgs.next_if(|msg| msg.role == Role::Tool) {
                let media = legacy.then_some(&mut images);
                parts.extend(encode_parts(msg, req, &ids, media));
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
        out["generationConfig"]["thinkingConfig"] = if legacy {
            let budget = match e {
                Effort::Minimal => 512,
                Effort::Low => 2048,
                Effort::Medium => 8192,
                Effort::High => 16384,
                Effort::XHigh => 24576,
            };
            json!({"thinkingBudget":budget,"includeThoughts":true})
        } else {
            let level = match e {
                Effort::Minimal | Effort::Low => "LOW",
                Effort::Medium => "MEDIUM",
                Effort::High | Effort::XHigh => "HIGH",
            };
            json!({"thinkingLevel":level,"includeThoughts":true})
        };
    }
    if !req.tools.is_empty() {
        let tools: Vec<_> = req
            .tools
            .iter()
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

fn call_id(val: &mut Value, id: &str, ids: &Ids<'_>) {
    if !id.starts_with(LOCAL_ID) {
        val["id"] = json!(ids.get(id));
    }
}

fn encode_parts(
    msg: &Message,
    req: &Request,
    ids: &Ids<'_>,
    mut media: Option<&mut Vec<Value>>,
) -> Vec<Value> {
    let mut out = Vec::new();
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
                call_id(&mut call, id, ids);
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
                let response = if *is_error {
                    json!({"error":text})
                } else {
                    json!({"output":text})
                };
                let mut result = json!({"name":name,"response":response});
                call_id(&mut result, id, ids);
                if let Some(media) = media.as_deref_mut() {
                    media.extend(images.iter().map(inline));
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
    out
}
