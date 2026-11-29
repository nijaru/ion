//! Chat-compatible streamed decoding and reasoning projection.
use super::*;

#[derive(Default)]
struct ChatCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThinkingSource {
    Plain,
    Structured,
}

pub(super) struct ChatState {
    pub(super) budget: ResponseBudget,
    text: Vec<(&'static str, String)>,
    thinking_source: Option<ThinkingSource>,
    // Stream one readable channel so dual fields cannot duplicate provisional
    // output. Completion projects the richer validated structured blocks.
    thinking_entry: Option<usize>,
    thinking_blocks: usize,
    reasoning_content: String,
    reasoning_details: Vec<Value>,
    wire: HttpWire,
    calls: BTreeMap<u64, ChatCall>,
    finish: Option<String>,
    openrouter_failure: Option<&'static str>,
    model: Option<String>,
    usage: UsageState,
}
impl Default for ChatState {
    fn default() -> Self {
        Self {
            budget: ResponseBudget::default(),
            text: Vec::new(),
            thinking_source: None,
            thinking_entry: None,
            thinking_blocks: 0,
            reasoning_content: String::new(),
            reasoning_details: Vec::new(),
            wire: HttpWire::ChatCompletions,
            calls: BTreeMap::new(),
            finish: None,
            openrouter_failure: None,
            model: None,
            usage: UsageState::default(),
        }
    }
}
impl ChatState {
    pub(super) fn new(wire: HttpWire) -> Self {
        Self {
            wire,
            ..Self::default()
        }
    }

    pub(super) fn accept(&mut self, value: &Value) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        if value.get("error").is_some_and(|v| !v.is_null()) {
            return Err(chat_stream_error(value));
        }
        if !value.is_object() {
            return Err(invalid("invalid Chat response object"));
        }
        if let Some(model) = optional_string(value, "model")? {
            if model.is_empty() {
                return Err(invalid("empty returned model"));
            }
            if self.model.as_deref().is_some_and(|old| old != model) {
                return Err(invalid("returned model changed within one response"));
            }
            if self.model.is_none() {
                self.budget.retain(model.len())?;
                self.model = Some(model.into());
            }
        }
        let mut events = Vec::new();
        if let Some(usage) = value.get("usage").filter(|v| !v.is_null()) {
            self.usage.set_chat(usage)?;
            events.push(ModelStreamEvent::Usage(self.usage.value()));
        }
        let choices = match value.get("choices") {
            Some(choices) => choices
                .as_array()
                .ok_or_else(|| invalid("invalid response choices"))?,
            None if !events.is_empty() => return Ok(events),
            None => return Err(invalid("missing response choices")),
        };
        if choices.len() > 1 {
            return Err(invalid("multiple response choices are unsupported"));
        }
        let Some(choice) = choices.first() else {
            return Ok(events);
        };
        if !choice.is_object() {
            return Err(invalid("invalid response choice"));
        }
        if let Some(index) = choice.get("index").filter(|value| !value.is_null())
            && index.as_u64() != Some(0)
        {
            return Err(invalid("unexpected response choice index"));
        }
        let finish = optional_string(choice, "finish_reason")?;
        // OpenRouter can mask upstream failures behind an ordinary stop. Keep
        // known failure codes across a trailing usage frame; don't treat an
        // unknown native reason as evidence of failure.
        if self.wire == HttpWire::OpenRouterChat
            && self.openrouter_failure.is_none()
            && let Some(reason) = choice.get("native_finish_reason").and_then(Value::as_str)
        {
            self.openrouter_failure = [
                "MALFORMED_RESPONSE",
                "OTHER",
                "insufficient_system_resource",
            ]
            .into_iter()
            .find(|known| reason.eq_ignore_ascii_case(known));
        }
        let delta = &choice["delta"];
        if !delta.is_null() && !delta.is_object() {
            return Err(invalid("invalid response delta"));
        }
        if let Some(role) = optional_string(delta, "role")?
            && role != "assistant"
        {
            return Err(invalid("invalid assistant delta role"));
        }
        if value.get("usage").is_none_or(Value::is_null)
            && let Some(usage) = choice.get("usage").filter(|usage| !usage.is_null())
        {
            self.usage.set_chat(usage)?;
            events.push(ModelStreamEvent::Usage(self.usage.value()));
        }
        if let Some(previous) = self.finish.as_deref() {
            // A usage trailer may carry an empty placeholder choice instead
            // of an empty choices array. It cannot amend the finished choice.
            let compatible_finish = match finish {
                Some(reason) => reason == previous,
                None => !events.is_empty(), // Only usage events can have been emitted here.
            };
            if !compatible_finish || !empty_post_finish_delta(delta) {
                return Err(invalid("contradictory choice after finish_reason"));
            }
            return Ok(events);
        }
        // These are output payloads, not metadata. Ignoring them could turn
        // a response that Ion cannot represent into an apparent text success.
        for field in ["function_call", "audio"] {
            if delta.get(field).is_some_and(|value| !value.is_null()) {
                return Err(unsupported(&format!(
                    "unsupported Chat Completions {field} delta"
                )));
            }
        }
        if let Some(details) = delta.get("reasoning_details").filter(|v| !v.is_null()) {
            let details = details
                .as_array()
                .ok_or_else(|| invalid("invalid reasoning_details delta"))?;
            if !details.is_empty() && self.wire != HttpWire::OpenRouterChat {
                return Err(unsupported("structured reasoning replay is unsupported"));
            }
            for detail in details {
                let index = append_openrouter_detail(
                    &mut self.reasoning_details,
                    detail,
                    &mut self.budget,
                )?;
                if openrouter_human_text(detail).is_none() {
                    events.push(ModelStreamEvent::OutputObserved);
                }
                if let Some(text) = openrouter_human_text(detail) {
                    self.thinking_source
                        .get_or_insert(ThinkingSource::Structured);
                    if self.thinking_source == Some(ThinkingSource::Structured) {
                        self.push_thinking(index, text, &mut events);
                    }
                }
            }
        }
        if let Some(reasoning) = chat_reasoning_delta(delta, self.wire)? {
            self.budget.retain(reasoning.len())?;
            self.reasoning_content.push_str(reasoning);
            self.thinking_source.get_or_insert(ThinkingSource::Plain);
            if self.thinking_source == Some(ThinkingSource::Plain) {
                self.push_thinking(0, reasoning, &mut events);
            }
        }
        for field in ["content", "refusal"] {
            if let Some(part) = optional_string(delta, field)?.filter(|s| !s.is_empty()) {
                self.budget.retain(part.len())?;
                let block = self
                    .text
                    .iter()
                    .position(|(source, _)| *source == field)
                    .unwrap_or_else(|| {
                        self.text.push((field, String::new()));
                        self.text.len() - 1
                    });
                self.text[block].1.push_str(part);
                events.push(ModelStreamEvent::TextDelta {
                    block,
                    text: part.into(),
                });
            }
        }
        if let Some(fragments) = delta.get("tool_calls").filter(|value| !value.is_null()) {
            let fragments = fragments
                .as_array()
                .ok_or_else(|| invalid("invalid tool_calls delta"))?;
            for fragment in fragments {
                if !fragment.is_object() {
                    return Err(invalid("invalid tool call fragment"));
                }
                let index = fragment["index"]
                    .as_u64()
                    .ok_or_else(|| invalid("tool call fragment missing index"))?;
                if let Some(kind) = optional_string(fragment, "type")?
                    && kind != "function"
                {
                    return Err(unsupported("unsupported tool call type"));
                }
                let function = &fragment["function"];
                if !function.is_null() && !function.is_object() {
                    return Err(invalid("invalid tool function delta"));
                }
                if !self.calls.contains_key(&index) {
                    self.budget.retain(std::mem::size_of::<ChatCall>())?;
                }
                let call = self.calls.entry(index).or_default();
                merge_call_metadata(
                    &mut call.id,
                    optional_string(fragment, "id")?,
                    &mut self.budget,
                )?;
                merge_call_metadata(
                    &mut call.name,
                    optional_string(function, "name")?,
                    &mut self.budget,
                )?;
                if let Some(args) = optional_string(function, "arguments")? {
                    self.budget.retain(args.len())?;
                    call.arguments.push_str(args);
                }
            }
            if !fragments.is_empty() {
                events.push(ModelStreamEvent::OutputObserved);
            }
        }
        if let Some(reason) = finish {
            self.finish = Some(reason.into());
        }
        Ok(events)
    }
    fn push_thinking(&mut self, index: usize, text: &str, events: &mut Vec<ModelStreamEvent>) {
        if self.thinking_entry != Some(index) {
            self.thinking_entry = Some(index);
            self.thinking_blocks += 1;
        }
        let block = self.thinking_blocks - 1;
        events.push(ModelStreamEvent::ThinkingDelta {
            block,
            text: text.into(),
        });
    }

    pub(super) fn complete(
        self,
        contract: &OutputContract,
    ) -> Result<ModelResponse, ProviderError> {
        if self.wire == HttpWire::OpenRouterChat
            && !self.reasoning_content.is_empty()
            && !self.reasoning_details.is_empty()
            && self.reasoning_details.iter().all(|detail| {
                detail["type"] == "reasoning.text"
                    && detail
                        .get("signature")
                        .is_none_or(|value| !has_content(value))
            })
            && self.reasoning_content
                != self
                    .reasoning_details
                    .iter()
                    .filter_map(|detail| detail["text"].as_str())
                    .collect::<String>()
        {
            return Err(invalid("OpenRouter plain reasoning and details disagree"));
        }
        let finish = self
            .finish
            .ok_or_else(|| transport("[DONE] arrived before finish_reason"))?;
        if finish == "stop"
            && let Some(reason) = self.openrouter_failure
            && self.calls.is_empty()
            && self.text.iter().all(|(_, text)| text.trim().is_empty())
        {
            // The engine will only retry this before observing output. In
            // particular, reasoning already shown to a reader isn't replayed.
            return Err(error(
                ProviderErrorKind::Server,
                &format!("OpenRouter returned no answer (upstream: {reason})"),
            ));
        }
        let termination = match finish.as_str() {
            "stop" | "tool_calls" => ResponseTermination::Completed,
            "length" => ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens),
            "content_filter" => ResponseTermination::Incomplete(IncompleteReason::ContentFilter),
            // Compatible servers sometimes report a failed generation without
            // a separate error envelope. This is not an unsupported dialect.
            "error" => {
                return Err(error(
                    ProviderErrorKind::Server,
                    "provider stopped generation with an error",
                ));
            }
            _ => return Err(unsupported("unsupported Chat Completions finish_reason")),
        };
        // Some OpenAI-compatible gateways end a streamed function call with
        // `stop` (e.g. Open WebUI #21768). Accept only complete calls on the
        // generic wire; do not relax the dedicated provider contracts.
        let compatible_stop = finish == "stop" && self.wire == HttpWire::ChatCompletions;
        if (finish == "tool_calls" && self.calls.is_empty())
            || (finish == "stop" && !self.calls.is_empty() && !compatible_stop)
        {
            return Err(invalid("finish_reason contradicts tool calls"));
        }
        let mut content = self
            .reasoning_details
            .iter()
            .filter_map(openrouter_human_text)
            .map(|text| Content::Thinking(text.to_owned()))
            .collect::<Vec<_>>();
        if content.is_empty() && !self.reasoning_content.is_empty() {
            content.push(Content::Thinking(self.reasoning_content.clone()));
        }
        content.extend(self.text.into_iter().map(|(_, text)| Content::Text(text)));
        if matches!(
            termination,
            ResponseTermination::Completed
                | ResponseTermination::Incomplete(IncompleteReason::MaxOutputTokens)
        ) {
            let mut ids = BTreeSet::new();
            for (_, call) in self.calls {
                if call.id.is_empty()
                    || !ids.insert(call.id.clone())
                    || !valid_identifier(&call.name)
                {
                    return Err(invalid("incomplete or duplicate streamed function call"));
                }
                let (arguments, raw_arguments) = parse_tool_arguments(call.arguments);
                if compatible_stop && raw_arguments.is_some() {
                    return Err(invalid(
                        "incomplete function arguments at finish_reason stop",
                    ));
                }
                content.push(Content::ToolCall(ToolCall {
                    id: call.id,
                    name: call.name,
                    arguments,
                    raw_arguments,
                }));
            }
        }
        let response = ModelResponse {
            message: Message {
                role: Role::Assistant,
                content,
                provider_replay: if !self.reasoning_details.is_empty() {
                    Some(ProviderReplay::new(
                        &contract.model.provider,
                        OPENROUTER_DETAILS_REPLAY,
                        Value::Array(self.reasoning_details),
                    ))
                } else if self.wire != HttpWire::ChatCompletions
                    && !self.reasoning_content.is_empty()
                {
                    Some(ProviderReplay::new(
                        &contract.model.provider,
                        if self.wire == HttpWire::OpenRouterChat {
                            OPENROUTER_PLAIN_REASONING_REPLAY
                        } else {
                            CHAT_REASONING_CONTENT_REPLAY
                        },
                        Value::String(self.reasoning_content),
                    ))
                } else {
                    None
                },
            },
            usage: self.usage.value(),
            termination,
            returned_model: self.model,
        };
        if response.is_complete() {
            validate_output(contract, &response)?;
        }
        Ok(response)
    }
}

// Omitted/null fields are continuations, not permission to discard mistyped
// semantics. In particular, discarded arguments can turn a corrupt call into
// a valid executable call using only its earlier fragments.
fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, ProviderError> {
    value
        .get(key)
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| invalid(&format!("invalid {key} delta field")))
        })
        .transpose()
}

fn merge_call_metadata(
    target: &mut String,
    part: Option<&str>,
    budget: &mut ResponseBudget,
) -> Result<(), ProviderError> {
    if let Some(part) = part.filter(|part| !part.is_empty()) {
        if target.is_empty() {
            budget.retain(part.len())?;
            target.push_str(part);
        } else if target != part {
            return Err(invalid("tool call metadata changed within one response"));
        }
    }
    Ok(())
}

fn append_openrouter_detail(
    details: &mut Vec<Value>,
    fragment: &Value,
    budget: &mut ResponseBudget,
) -> Result<usize, ProviderError> {
    if !valid_openrouter_detail(fragment) {
        return Err(invalid("invalid OpenRouter reasoning detail"));
    }
    let kind = fragment["type"].as_str().expect("validated detail type");
    let payload = match kind {
        "reasoning.text" => "text",
        "reasoning.summary" => "summary",
        _ => {
            budget.retain(std::mem::size_of::<Value>())?;
            budget.retain_value(fragment)?;
            details.push(fragment.clone());
            return Ok(details.len() - 1);
        }
    };
    if let Some(last) = details.last_mut().filter(|last| {
        last["type"] == kind && (last.get(payload).is_some() || fragment.get(payload).is_some())
    }) {
        let last_fields = last.as_object_mut().expect("validated detail object");
        let fragment_fields = fragment.as_object().expect("validated detail object");
        let compatible = fragment_fields.iter().all(|(key, value)| {
            key == "type"
                || key == payload
                || last_fields
                    .get(key)
                    .is_none_or(|old| old.is_null() || value.is_null() || old == value)
        });
        if compatible {
            let suffix = fragment.get(payload).and_then(Value::as_str).unwrap_or("");
            if !suffix.is_empty() {
                budget.retain(suffix.len())?;
                if let Some(Value::String(text)) = last_fields.get_mut(payload) {
                    text.push_str(suffix);
                } else {
                    last_fields.insert(payload.into(), Value::String(suffix.into()));
                }
            }
            for (key, value) in fragment_fields {
                if key != "type" && key != payload && !value.is_null() {
                    let slot = last_fields.entry(key).or_insert(Value::Null);
                    if slot.is_null() {
                        budget.retain(key.len())?;
                        budget.retain_value(value)?;
                        *slot = value.clone();
                    }
                }
            }
            return Ok(details.len() - 1);
        }
    }
    budget.retain(std::mem::size_of::<Value>())?;
    budget.retain_value(fragment)?;
    details.push(fragment.clone());
    Ok(details.len() - 1)
}

// Called only after detail validation, at the adapter projection boundary.
fn openrouter_human_text(detail: &Value) -> Option<&str> {
    match detail["type"].as_str() {
        Some("reasoning.text") => detail["text"].as_str(),
        Some("reasoning.summary") => detail["summary"].as_str(),
        _ => None,
    }
    .filter(|text| !text.is_empty())
}

pub(super) fn chat_reasoning_delta(
    delta: &Value,
    wire: HttpWire,
) -> Result<Option<&str>, ProviderError> {
    let reasoning = optional_string(delta, "reasoning")?.filter(|s| !s.is_empty());
    let content = optional_string(delta, "reasoning_content")?.filter(|s| !s.is_empty());
    let other = optional_string(delta, "reasoning_text")?.filter(|s| !s.is_empty());
    if wire == HttpWire::ChatCompletions {
        // Generic endpoints use several spellings, sometimes emitting the
        // same text under multiple keys. Display one, without claiming replay.
        let mut aliases = [content, reasoning, other].into_iter().flatten();
        let selected = aliases.next();
        if aliases.any(|alias| Some(alias) != selected) {
            return Err(invalid("conflicting Chat Completions reasoning aliases"));
        }
        return Ok(selected);
    }
    if other.is_some() {
        return Err(unsupported("unexpected reasoning field for route"));
    }
    match wire {
        HttpWire::OpenRouterChat => {
            if reasoning.is_some() && content.is_some() && reasoning != content {
                return Err(invalid("conflicting OpenRouter reasoning aliases"));
            }
            Ok(reasoning.or(content))
        }
        HttpWire::DeepSeekChat | HttpWire::MiMoChat => {
            if reasoning.is_some() {
                return Err(unsupported("unexpected reasoning field for route"));
            }
            Ok(content)
        }
        _ if reasoning.is_some() || content.is_some() => Err(unsupported(
            "reasoning content cannot be replayed by this transport",
        )),
        _ => Ok(None),
    }
}

pub(super) fn has_content(value: &Value) -> bool {
    !value.is_null() && value != "" && value.as_array().is_none_or(|items| !items.is_empty())
}

pub(super) fn empty_post_finish_delta(delta: &Value) -> bool {
    if delta.is_null() {
        return true;
    }
    let Some(fields) = delta.as_object() else {
        return false;
    };
    fields.iter().all(|(name, value)| match name.as_str() {
        "role" => value.is_null() || value == "assistant",
        "content" | "refusal" => value.is_null() || value == "",
        "audio" | "function_call" => value.is_null(),
        "tool_calls" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        "reasoning" | "reasoning_content" | "reasoning_text" => value.is_null() || value == "",
        "reasoning_details" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        _ => false,
    })
}

#[derive(Default)]
pub(super) struct UsageState {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
}
impl UsageState {
    pub(super) fn value(&self) -> Usage {
        Usage {
            input_tokens: self.input,
            output_tokens: self.output,
            cache_read_input_tokens: self.cache_read,
            cache_write_input_tokens: self.cache_write,
        }
    }
    pub(super) fn set_chat(&mut self, value: &Value) -> Result<(), ProviderError> {
        let fields = value
            .as_object()
            .ok_or_else(|| invalid("invalid Chat Completions usage"))?;
        if let Some(input) = fields.get("prompt_tokens") {
            self.input = Some(
                input
                    .as_u64()
                    .ok_or_else(|| invalid("invalid prompt token count"))?,
            );
        }
        if let Some(output) = fields.get("completion_tokens") {
            self.output = Some(
                output
                    .as_u64()
                    .ok_or_else(|| invalid("invalid completion token count"))?,
            );
        }
        if let Some(details) = fields
            .get("prompt_tokens_details")
            .filter(|value| !value.is_null())
        {
            let details = details
                .as_object()
                .ok_or_else(|| invalid("invalid prompt token details"))?;
            if let Some(value) = details.get("cached_tokens") {
                self.cache_read = Some(
                    value
                        .as_u64()
                        .ok_or_else(|| invalid("invalid cached token count"))?,
                );
            }
            if let Some(value) = details.get("cache_write_tokens") {
                self.cache_write = Some(
                    value
                        .as_u64()
                        .ok_or_else(|| invalid("invalid cache write token count"))?,
                );
            }
        }
        if let (Some(total), Some(read), Some(write)) =
            (self.input, self.cache_read, self.cache_write)
            && read.checked_add(write).is_none_or(|cached| cached > total)
        {
            return Err(invalid("cache token counts exceed prompt token count"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod cache_usage_tests {
    use super::*;

    #[test]
    fn prompt_cache_usage_remains_separate_from_total_input() {
        let mut usage = UsageState::default();
        usage
            .set_chat(&json!({
                "prompt_tokens": 1_000,
                "completion_tokens": 50,
                "prompt_tokens_details": {
                    "cached_tokens": 700,
                    "cache_write_tokens": 200
                }
            }))
            .unwrap();
        assert_eq!(usage.value(), Usage::known_with_cache(1_000, 50, 700, 200));
        assert_eq!(usage.value().uncached_input_tokens(), Some(100));
    }

    #[test]
    fn prompt_cache_subcounts_cannot_exceed_total_input() {
        let mut usage = UsageState::default();
        let error = usage
            .set_chat(&json!({
                "prompt_tokens": 100,
                "completion_tokens": 1,
                "prompt_tokens_details": {
                    "cached_tokens": 90,
                    "cache_write_tokens": 20
                }
            }))
            .unwrap_err();
        assert!(error.message.contains("exceed prompt token count"));
    }
}
