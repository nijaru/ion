use std::collections::HashSet;

use serde_json::{Value, json};

use super::*;
use crate::{Effort, OpaqueSig, ProviderId, Request, StopReason, Usage};

const LOCAL_ID: &str = "ion-gemini-local-";

pub fn encode_request(req: &Request) -> Result<Value, WireError> {
    let mut sys: Vec<_> = req.system.iter().map(|s| json!({"text":s})).collect();
    let mut contents = Vec::new();
    let mut msgs = req.messages.iter().peekable();
    while let Some(msg) = msgs.next() {
        if msg.role == Role::System {
            sys.extend(msg.parts.iter().filter_map(|p| match p {
                ContentPart::Text(s) => Some(json!({"text":s})),
                _ => None,
            }));
            continue;
        }
        let mut parts = encode_parts(&msg.parts, &req.model.provider);
        if msg.role == Role::Tool {
            // Gemini validates parallel function responses as a single user turn.
            while let Some(msg) = msgs.next_if(|msg| msg.role == Role::Tool) {
                parts.extend(encode_parts(&msg.parts, &req.model.provider));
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
    }
    let mut out = json!({
        "contents":contents,"generationConfig":{"maxOutputTokens":req.max_output}
    });
    if !sys.is_empty() {
        out["systemInstruction"] = json!({"parts":sys});
    }
    if let Some(e) = req.effort {
        let level = match e {
            Effort::Low => "LOW",
            Effort::Medium => "MEDIUM",
            Effort::High | Effort::XHigh => "HIGH",
        };
        out["generationConfig"]["thinkingConfig"] =
            json!({"thinkingLevel":level,"includeThoughts":true});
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

fn call_id(val: &mut Value, id: &str) {
    if !id.starts_with(LOCAL_ID) {
        val["id"] = json!(id);
    }
}

fn encode_parts(parts: &[ContentPart], provider: &ProviderId) -> Vec<Value> {
    let mut out = Vec::new();
    let mut attached = None;
    for part in parts {
        let sig = attached.take();
        let mut val = match part {
            ContentPart::Text(s) => {
                let mut val = json!({"text":s});
                if let Some(("text", s)) = sig {
                    val["thoughtSignature"] = json!(s);
                }
                val
            }
            ContentPart::Image(img) => inline(img),
            ContentPart::Reasoning { text, sig } => match sig {
                Some(sig) if &sig.provider == provider => {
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
                    let mut val = json!({"thought":true,"text":text});
                    if let Some(s) = sig.payload.as_str() {
                        val["thoughtSignature"] = json!(s);
                    }
                    val
                }
                Some(_) if !text.is_empty() => json!({"text":text}),
                _ => continue,
            },
            ContentPart::ToolCall { id, name, args } => {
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
                let response = if *is_error {
                    json!({"error":text})
                } else {
                    json!({"output":text})
                };
                let mut result = json!({"name":name,"response":response});
                call_id(&mut result, id);
                if !images.is_empty() {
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

#[derive(Debug)]
pub struct GeminiDecoder {
    provider: ProviderId,
    parts: Vec<ContentPart>,
    ids: HashSet<String>,
    first_signed: Option<bool>,
    thinking: bool,
    unsigned_text: bool,
    stop: Option<StopReason>,
    usage: Option<Usage>,
    output: u64,
    thoughts: u64,
    id: Option<String>,
    terminal: Terminal,
    budget: Budget,
}

impl Default for GeminiDecoder {
    fn default() -> Self {
        Self::new(ProviderId("gemini".into()))
    }
}

impl GeminiDecoder {
    pub fn new(provider: ProviderId) -> Self {
        Self {
            provider,
            parts: Vec::new(),
            ids: HashSet::new(),
            first_signed: None,
            thinking: false,
            unsigned_text: false,
            stop: None,
            usage: None,
            output: 0,
            thoughts: 0,
            id: None,
            terminal: Terminal::default(),
            budget: Budget::default(),
        }
    }

    pub fn feed(&mut self, ev: &SseEvent) -> Result<Vec<StreamEvent>, WireError> {
        self.frame(ev).map(Frame::events)
    }

    pub(crate) fn frame(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
        if let Some(out) = self.terminal.replay() {
            return out;
        }
        let out = self.decode(ev);
        self.terminal.record(&out);
        out
    }

    fn decode(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
        let val = packet(ev)?;
        if self.id.is_none() {
            self.id = val["responseId"].as_str().map(str::to_owned);
        }
        let u = &val["usageMetadata"];
        let mut progress = u.is_object();
        if u.is_object() {
            let prior = self.usage.unwrap_or_default();
            self.output = u["candidatesTokenCount"].as_u64().unwrap_or(self.output);
            self.thoughts = u["thoughtsTokenCount"].as_u64().unwrap_or(self.thoughts);
            self.thinking |= self.thoughts > 0;
            self.usage = Some(Usage {
                input: u["promptTokenCount"].as_u64().unwrap_or(prior.input),
                output: self.output.saturating_add(self.thoughts),
                cache_read: u["cachedContentTokenCount"]
                    .as_u64()
                    .unwrap_or(prior.cache_read),
                cache_write: 0,
            });
        }
        let mut out = Vec::new();
        for c in array(&val["candidates"]) {
            if c["index"].as_u64().is_some_and(|i| i != 0) {
                continue;
            }
            let parts = array(&c["content"]["parts"]);
            let reason = c["finishReason"]
                .as_str()
                .filter(|s| *s != "FINISH_REASON_UNSPECIFIED");
            if self.stop.is_some() && (!parts.is_empty() || reason.is_some()) {
                return Err(protocol("Gemini candidate changed after finishReason"));
            }
            progress |= !parts.is_empty() || reason.is_some();
            for part in parts {
                self.part(part, &mut out)?;
            }
            if let Some(s) = reason {
                self.stop = Some(self.stop_reason(s)?);
            }
        }
        if let Some(s) = val["promptFeedback"]["blockReason"].as_str()
            && s != "BLOCK_REASON_UNSPECIFIED"
        {
            if self.stop.is_some() {
                return Err(protocol("Gemini block reason after finishReason"));
            }
            self.stop = Some(StopReason::ContentFilter);
            progress = true;
        }
        self.check_signature()?;
        Ok(if progress {
            Frame::Progress(out)
        } else {
            Frame::Ignored
        })
    }

    pub fn finish(self) -> Result<Response, WireError> {
        match (self.terminal, self.stop) {
            (Terminal::Open, Some(stop)) => Ok(Response {
                parts: self.parts,
                stop,
                usage: self.usage,
                response_id: self.id,
            }),
            (terminal, _) => terminal.finish("missing Gemini finishReason"),
        }
    }

    fn part(&mut self, part: &Value, out: &mut Vec<StreamEvent>) -> Result<(), WireError> {
        let sig = part
            .get("thoughtSignature")
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| protocol("invalid Gemini thoughtSignature"))
            })
            .transpose()?;
        let thought = part["thought"] == true;
        self.thinking |= thought || sig.is_some();
        if sig.is_none()
            && !thought
            && part["text"] == ""
            && part.get("functionCall").is_none()
            && part.get("inlineData").is_none()
        {
            return Ok(());
        }
        let prior = std::mem::take(&mut self.unsigned_text);
        if let Some(img) = part.get("inlineData").filter(|_| thought) {
            field(img, "mimeType")?;
            field(img, "data")?;
            self.budget.add(1, 0)?;
            self.budget.metadata(serialized_len(part)?)?;
            self.parts.push(ContentPart::Reasoning {
                text: String::new(),
                sig: self.sig(Some(part.clone())),
            });
            return self.check_signature();
        }
        self.budget.metadata(sig.map_or(0, str::len))?;
        if let Some(call) = part.get("functionCall") {
            if call["willContinue"] == true
                || call.get("partialArgs").is_some()
                || part["willContinue"] == true
            {
                return Err(truncated("Gemini returned partial function arguments"));
            }
            let id = match call.get("id") {
                Some(_) => field(call, "id")?.to_owned(),
                None => format!("{LOCAL_ID}{}", self.ids.len()),
            };
            let name = field(call, "name")?;
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            let raw = args.to_string();
            self.budget.add(1, raw.len())?;
            self.budget.metadata(id.len().saturating_add(name.len()))?;
            let p = tool(&id, name, args)?;
            if !self.ids.insert(id.clone()) {
                return Err(protocol("duplicate tool call ID"));
            }
            self.first_signed.get_or_insert(sig.is_some());
            self.check_signature()?;
            self.attach(&id, sig)?;
            out.push(delta(&id, Some(name), &raw));
            self.parts.push(p);
        } else if thought {
            let s = part["text"].as_str().unwrap_or_default();
            self.budget.add(1, s.len())?;
            if !s.is_empty() {
                out.push(StreamEvent::ReasoningDelta(s.into()));
            }
            self.parts.push(ContentPart::Reasoning {
                text: s.into(),
                sig: self.sig(sig.map(|s| json!(s))),
            });
        } else if let Some(s) = part["text"].as_str() {
            self.unsigned_text = sig.is_none();
            let merge = prior && self.unsigned_text;
            self.budget.add(usize::from(!merge), s.len())?;
            self.attach("text", sig)?;
            if !s.is_empty() {
                out.push(StreamEvent::TextDelta(s.into()));
            }
            if merge && let Some(ContentPart::Text(buf)) = self.parts.last_mut() {
                buf.push_str(s);
            } else {
                self.parts.push(ContentPart::Text(s.into()));
            }
        } else if let Some(img) = part.get("inlineData") {
            let media_type = field(img, "mimeType")?;
            let data = field(img, "data")?;
            self.budget.add(1, 0)?;
            self.budget
                .metadata(media_type.len().saturating_add(data.len()))?;
            self.attach("image", sig)?;
            self.parts.push(ContentPart::Image(ImageData {
                media_type: media_type.into(),
                data_b64: data.into(),
            }));
        } else if sig.is_some() {
            self.budget.add(1, 0)?;
            self.attach("text", sig)?;
            self.parts.push(ContentPart::Text(String::new()));
        }
        self.check_signature()
    }

    fn sig(&self, payload: Option<Value>) -> Option<OpaqueSig> {
        payload.map(|payload| OpaqueSig {
            provider: self.provider.clone(),
            payload,
        })
    }

    fn attach(&mut self, target: &str, sig: Option<&str>) -> Result<(), WireError> {
        if let Some(s) = sig {
            self.budget.add(1, 0)?;
            // Gemini binds signatures to the original part. An adjacent marker keeps public text
            // and tool calls in their neutral forms without moving the signature on replay.
            self.parts.push(ContentPart::Reasoning {
                text: String::new(),
                sig: self.sig(Some(json!({"target":target,"thoughtSignature":s}))),
            });
        }
        Ok(())
    }

    fn check_signature(&self) -> Result<(), WireError> {
        if self.thinking && self.first_signed == Some(false) {
            return Err(protocol(
                "first Gemini function call is missing a thoughtSignature",
            ));
        }
        Ok(())
    }

    fn stop_reason(&self, s: &str) -> Result<StopReason, WireError> {
        Ok(match s {
            "STOP" if !self.ids.is_empty() => StopReason::ToolUse,
            "STOP" => StopReason::EndTurn,
            "MAX_TOKENS" if !self.ids.is_empty() => {
                return Err(truncated(
                    "Gemini stopped at the token limit during a tool call",
                ));
            }
            "MAX_TOKENS" => StopReason::MaxTokens,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
            | "IMAGE_SAFETY" => StopReason::ContentFilter,
            "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
                return Err(protocol("Gemini rejected a function call"));
            }
            _ => StopReason::Other(s.into()),
        })
    }
}

#[cfg(test)]
mod tests;
