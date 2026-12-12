use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::{Request, Role, ToolPeriod, ToolSpec, WireError};

/// An inline item cannot remove a tool or redefine a top-level name. Start a
/// fresh declaration prefix there, or when a mask needs top-level definitions.
/// Trim before sizing and hashing, not just when encoding the HTTP body.
pub(crate) fn retain_additions(history: &mut Vec<ToolPeriod>, tools: &[ToolSpec]) {
    let mut names: BTreeSet<_> = tools.iter().map(|t| t.name.as_str()).collect();
    let mut start = 0;
    for (i, period) in history.iter().enumerate().rev() {
        if period
            .previous
            .iter()
            .any(|t| !names.contains(t.name.as_str()))
        {
            start = i + 1;
            break;
        }
        for name in &period.added {
            names.remove(name.as_str());
        }
        if !period.disabled.is_empty() {
            start = i;
            break;
        }
    }
    let mut inline = BTreeSet::new();
    for (i, period) in history.iter().enumerate().skip(start) {
        if period
            .previous
            .iter()
            .any(|t| !inline.contains(t.name.as_str()))
        {
            start = i + 1;
            inline.clear();
        } else {
            inline.extend(period.added.iter().map(String::as_str));
        }
    }
    history.drain(..start);
    history.retain(|p| !p.added.is_empty() || !p.previous.is_empty());
}

pub(super) fn definition(t: &ToolSpec) -> Value {
    json!({"type":"function","name":t.name,"description":t.description,
        "parameters":t.schema,"strict":false})
}

pub(super) fn encode(req: &Request, changes: &mut Vec<(usize, Value)>) -> Result<Value, WireError> {
    if let Some(history) = req.tool_history.as_deref().filter(|h| !h.is_empty()) {
        let mut specs: BTreeMap<_, _> = crate::codec::declarations(req)?
            .into_iter()
            .map(|t| (t.name.as_str(), t))
            .collect();
        let mut end = req
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count()
            + 1;
        let invalid = || WireError::InvalidRequest("invalid Responses tool history".into());
        let mut replaced = BTreeSet::new();
        for period in history.iter().rev() {
            let mut tools = Vec::new();
            for name in &period.added {
                replaced.remove(name);
                tools.push(*specs.get(name.as_str()).ok_or_else(invalid)?);
            }
            for t in &period.previous {
                replaced.insert(&t.name);
                tools.push(*specs.get(t.name.as_str()).ok_or_else(invalid)?);
            }
            period.rewind(&mut specs, end)?;
            end = period.through;
            tools.sort_unstable_by_key(|t| &t.name);
            if tools.is_empty() {
                return Err(invalid());
            }
            changes.push((
                end,
                json!({"type":"additional_tools","role":"developer",
                "tools":tools.into_iter().map(definition).collect::<Vec<_>>() }),
            ));
        }
        if !replaced.is_empty() || !req.inactive_tools.is_empty() {
            return Err(invalid());
        }
        return Ok(super::body(req, specs.into_values()));
    }
    if req.inactive_tools.is_empty() {
        Ok(super::body(req, &req.tools))
    } else {
        let mut out = super::body(req, crate::codec::declarations(req)?);
        out["tool_choice"] = if req.tools.is_empty() {
            json!("none")
        } else {
            json!({"type":"allowed_tools", "mode":"auto", "tools":req.tools.iter()
                .map(|t| json!({"type":"function", "name":t.name})).collect::<Vec<_>>()})
        };
        Ok(out)
    }
}
