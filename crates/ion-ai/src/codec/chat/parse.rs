use super::*;

pub(super) fn optional<'a>(val: &'a Value, key: &str) -> Result<Option<&'a str>, WireError> {
    match &val[key] {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        _ => field(val, key).map(Some),
    }
}

pub(super) fn selected_choice(choices: &[Value]) -> Result<Option<&Value>, WireError> {
    let mut selected = None;
    for choice in choices {
        // A single choice may omit its index. Never splice fragments from
        // ambiguous alternatives into the same tool arguments.
        match choice.get("index") {
            None if choices.len() == 1 && choice.is_object() => {}
            Some(index) if index.as_u64() == Some(0) => {}
            Some(index) if index.is_u64() => continue,
            _ => return Err(protocol("invalid Chat Completions choice index")),
        }
        if selected.replace(choice).is_some() {
            return Err(protocol("duplicate Chat Completions choice zero"));
        }
    }
    Ok(selected)
}

pub(super) fn empty_trailer(delta: &Value) -> bool {
    let Some(fields) = delta.as_object() else {
        return delta.is_null();
    };
    let empty = |v: &Value| v.is_null() || v == "";
    fields.iter().all(|(key, v)| match key.as_str() {
        "role" => v == "assistant",
        "content" => empty(v),
        "function_call" => empty_function(v),
        _ => false,
    })
}

fn empty_function(v: &Value) -> bool {
    v.is_null()
        || v.as_object().is_some_and(|call| {
            call.iter().all(|(k, v)| {
                matches!(k.as_str(), "name" | "arguments") && (v.is_null() || v == "")
            })
        })
}

pub(super) struct Delta<'a> {
    pub reasoning: Option<&'a str>,
    pub details: &'a [Value],
    pub content: Option<&'a str>,
    pub refusal: Option<&'a str>,
    pub calls: &'a [Value],
}

impl<'a> Delta<'a> {
    pub fn parse(val: &'a Value) -> Result<Self, WireError> {
        if !val.is_null() && !val.is_object() {
            return Err(protocol("invalid Chat Completions delta"));
        }
        if !val["role"].is_null() && val["role"] != "assistant" {
            return Err(protocol("unexpected Chat Completions role"));
        }
        // Some servers include an empty legacy placeholder on every frame.
        if !empty_function(&val["function_call"]) {
            return Err(protocol(
                "unsupported legacy Chat Completions function_call",
            ));
        }
        let calls = match &val["tool_calls"] {
            Value::Null => &[][..],
            Value::Array(calls) => calls.as_slice(),
            _ => return Err(protocol("invalid Chat Completions tool_calls")),
        };
        let details = match &val["reasoning_details"] {
            Value::Null => &[][..],
            Value::Array(details) => details.as_slice(),
            _ => return Err(protocol("invalid Chat Completions reasoning_details")),
        };
        Ok(Self {
            reasoning: optional(val, "reasoning_content")?.or(optional(val, "reasoning")?),
            details,
            content: optional(val, "content")?,
            refusal: optional(val, "refusal")?,
            calls,
        })
    }
}

pub(super) struct CallDelta<'a> {
    pub index: u64,
    pub id: Option<&'a str>,
    pub name: Option<&'a str>,
    pub args: &'a str,
}

impl<'a> CallDelta<'a> {
    pub fn parse(val: &'a Value) -> Result<Self, WireError> {
        if !val["type"].is_null() && val["type"] != "function" {
            return Err(protocol("unsupported Chat Completions tool type"));
        }
        let function = &val["function"];
        if !function.is_null() && !function.is_object() {
            return Err(protocol("invalid Chat Completions function delta"));
        }
        let id = optional(val, "id")?;
        if id.is_some_and(|id| id.len() > MAX_CALL_ID) {
            return Err(protocol("Chat Completions call ID exceeds 256 bytes"));
        }
        Ok(Self {
            index: index(val, "index")?,
            id,
            name: optional(function, "name")?,
            args: optional(function, "arguments")?.unwrap_or_default(),
        })
    }
}
