mod request;
pub use request::{encode_request, maskable};

use std::collections::HashSet;

use serde_json::{Value, json};

use super::*;
use crate::{ModelId, OpaqueSig, ProviderId, ReplaySource, StopReason, Usage};

const LOCAL_ID: &str = "ion-gemini-local-";

pub(crate) fn model_id(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

// These unversioned Gemini IDs use levels, linked calls and validated tools.
// Rolling aliases have their own levels, independent of past targets.
pub(crate) fn unversioned_levels(model: &str) -> Option<&'static [Effort]> {
    match model_id(model) {
        "gemini-flash-latest" | "gemini-pro-latest" => Some(&Effort::ALL[1..4]),
        "gemini-flash-lite-latest" | "gemini-robotics-er-2-preview" => Some(&Effort::ALL[..4]),
        "gemini-helium" => Some(Effort::STANDARD),
        _ => None,
    }
}

pub fn supported_efforts(model: &str) -> &'static [Effort] {
    match model_id(model) {
        "gemini-4-hydrogen" | "gemini-4-neon" => &Effort::STANDARD[1..],
        "gemini-4-argon" | "gemini-4-carbon" | "gemini-3.8-flash" | "gemini-3.1-pro-preview" => {
            &Effort::ALL[1..4]
        }
        _ => unversioned_levels(model).unwrap_or(&Effort::ALL[..4]),
    }
}

pub fn supports_off(model: &str) -> bool {
    let model = model_id(model);
    major(model).is_some_and(|v| v < 3) && !model.contains("2.5-pro")
}

fn major(model: &str) -> Option<u32> {
    // Hosts can prefix model IDs with a vendor or route.
    let model = model.to_ascii_lowercase();
    let (_, version) = model.split_once("gemini-")?;
    let version = version.strip_prefix("live-").unwrap_or(version);
    version
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[derive(Debug)]
pub struct GeminiDecoder {
    provider: ProviderId,
    source: Option<ReplaySource>,
    parts: Vec<ContentPart>,
    ids: HashSet<String>,
    require_signature: bool,
    first_signed: Option<bool>,
    partial_call: bool,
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
            source: None,
            parts: Vec::new(),
            ids: HashSet::new(),
            require_signature: true,
            first_signed: None,
            partial_call: false,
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

    pub fn for_model(provider: ProviderId, model: &str) -> Self {
        Self {
            require_signature: major(model).is_none_or(|v| v >= 3),
            source: Some(ReplaySource {
                scope: None,
                model: ModelRef {
                    provider: provider.clone(),
                    model: ModelId(model.into()),
                },
                api: Some(WireFormat::Gemini),
            }),
            ..Self::new(provider)
        }
    }

    decoder_frames!();

    fn decode(&mut self, ev: &SseEvent) -> Result<Frame, WireError> {
        let val = packet(ev)?;
        let candidate = selected(&val, "candidates")?.unwrap_or(&Value::Null);
        let parts = objects(optional_object(candidate, "content")?, "parts")?;
        for part in parts {
            validate_part(part)?;
        }
        let reason =
            optional_str(candidate, "finishReason")?.filter(|s| *s != "FINISH_REASON_UNSPECIFIED");
        let block = optional_str(optional_object(&val, "promptFeedback")?, "blockReason")?;
        let u = optional_object(&val, "usageMetadata")?;
        let prior = self.usage.unwrap_or_default();
        let output = optional_count(u, "candidatesTokenCount")?.unwrap_or(self.output);
        let thoughts = optional_count(u, "thoughtsTokenCount")?.unwrap_or(self.thoughts);
        let next = Usage {
            input: optional_count(u, "promptTokenCount")?.unwrap_or(prior.input),
            output: output.saturating_add(thoughts),
            cache_read: optional_count(u, "cachedContentTokenCount")?.unwrap_or(prior.cache_read),
            cache_write: 0,
        };
        self.budget.bind(&mut self.id, &val, "responseId")?;
        self.output = output;
        self.thoughts = thoughts;
        self.thinking |= thoughts > 0;
        let mut progress = next != prior;
        if progress {
            self.usage = Some(next);
        }
        let mut out = Vec::new();
        if !candidate.is_null() {
            if self.stop.is_some() && (!parts.is_empty() || reason.is_some()) {
                return Err(protocol("Gemini candidate changed after finishReason"));
            }
            let before = self.parts.len();
            for part in parts {
                self.part(part, &mut out)?;
            }
            progress |= reason.is_some() || !out.is_empty() || self.parts.len() != before;
            if let Some(s) = reason {
                self.stop = Some(self.stop_reason(s)?);
            }
        }
        if let Some(s) = block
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

    pub fn finish(mut self) -> Result<Response, WireError> {
        let stop = match (self.terminal, self.stop) {
            (Terminal::Open, Some(stop)) => stop,
            (terminal, _) => return terminal.finish("missing Gemini finishReason"),
        };
        if stop == StopReason::MaxTokens {
            self.parts.retain(|part| part.text().is_some());
        } else if self.partial_call {
            return Err(truncated("Gemini returned partial function arguments"));
        }
        Ok(Response {
            parts: self.parts,
            stop,
            usage: self.usage,
            response_id: self.id,
        })
    }

    fn part(&mut self, part: &Value, out: &mut Vec<StreamEvent>) -> Result<(), WireError> {
        let sig = part["thoughtSignature"].as_str();
        let image = part.get("inlineData").filter(|v| !v.is_null());
        let thought = part["thought"] == true;
        self.thinking |= thought || sig.is_some();
        if sig.is_none()
            && !thought
            && part["text"] == ""
            && part["functionCall"].is_null()
            && part["inlineData"].is_null()
        {
            return Ok(());
        }
        let prior = std::mem::take(&mut self.unsigned_text);
        if thought && image.is_some() {
            self.budget.add(1, 0)?;
            self.budget.metadata(serialized_len(part)?)?;
            self.parts.push(ContentPart::Reasoning {
                text: String::new(),
                sig: self.sig(Some(part.clone())),
                source: self.source.clone(),
            });
            return self.check_signature();
        }
        self.budget.metadata(sig.map_or(0, str::len))?;
        if let Some(call) = part.get("functionCall").filter(|v| !v.is_null()) {
            if call["willContinue"] == true
                || !call["partialArgs"].is_null()
                || part["willContinue"] == true
            {
                // The finishReason may arrive in a later frame.
                self.budget.add(1, serialized_len(call)?)?;
                self.partial_call = true;
                return Ok(());
            }
            let id = match optional_str(call, "id")? {
                Some(id) => id.to_owned(),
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
                source: self.source.clone(),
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
        } else if let Some(img) = image {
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
                source: self.source.clone(),
            });
        }
        Ok(())
    }

    fn check_signature(&self) -> Result<(), WireError> {
        if self.require_signature && self.thinking && self.first_signed == Some(false) {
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
            "MAX_TOKENS" | "CONTINUATION" => StopReason::MaxTokens,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
            | "IMAGE_SAFETY" => StopReason::ContentFilter,
            "MALFORMED_RESPONSE" => {
                return Err(truncated("Gemini finishReason: MALFORMED_RESPONSE"));
            }
            "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
                return Err(protocol(format!("Gemini rejected a function call: {s}")));
            }
            _ => StopReason::Other(s.into()),
        })
    }
}

#[cfg(test)]
mod tests;

fn validate_part(part: &Value) -> Result<(), WireError> {
    // Part.data is a union. Thought flags and signatures are independent metadata.
    let variants = [
        "text",
        "inlineData",
        "fileData",
        "functionCall",
        "functionResponse",
        "toolCall",
        "toolResponse",
        "executableCode",
        "codeExecutionResult",
    ];
    if variants
        .into_iter()
        .filter(|key| !part[*key].is_null())
        .count()
        > 1
    {
        return Err(protocol("multiple Gemini Part data variants"));
    }
    let call = optional_object(part, "functionCall")?;
    let image = optional_object(part, "inlineData")?;
    if !image.is_null() {
        field(image, "mimeType")?;
        field(image, "data")?;
    }
    optional_str(part, "text")?;
    if optional_str(part, "thoughtSignature")? == Some("") {
        return Err(protocol("invalid Gemini thoughtSignature"));
    }
    optional_str(call, "id")?;
    optional_str(call, "name")?;
    objects(call, "partialArgs")?;
    if let Some(args) = call.get("args")
        && !args.is_object()
    {
        return Err(protocol("invalid Gemini function arguments"));
    }
    for flag in [
        &part["thought"],
        &part["willContinue"],
        &call["willContinue"],
    ] {
        if !flag.is_null() && !flag.is_boolean() {
            return Err(protocol("invalid Gemini part flag"));
        }
    }
    Ok(())
}
