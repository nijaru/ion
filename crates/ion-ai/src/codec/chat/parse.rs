use super::*;

pub(super) fn optional<'a>(val: &'a Value, key: &str) -> Result<Option<&'a str>, WireError> {
    Ok(optional_str(val, key)?.filter(|s| !s.is_empty()))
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
    pub calls: Vec<CallDelta<'a>>,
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
        let items = objects(val, "tool_calls")?;
        if items.len() > budget::MAX_PARTS {
            return Err(protocol("too many Chat Completions calls in delta"));
        }
        let mut calls = Vec::with_capacity(items.len());
        let mut seen = HashSet::new();
        for item in items {
            let call = CallDelta::parse(item)?;
            if items.len() > 1 && !seen.insert(call.index) {
                return Err(protocol("duplicate Chat Completions tool index in delta"));
            }
            calls.push(call);
        }
        let details = objects(val, "reasoning_details")?;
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
        let function = optional_object(val, "function")?;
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
