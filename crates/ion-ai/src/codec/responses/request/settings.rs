use serde_json::{Value, json};

use crate::{Effort, Request, Role, WireError};

use super::reasoning;

pub(super) fn encode(req: &Request, out: &mut Value) -> Result<Vec<(usize, Value)>, WireError> {
    let Some(history) = &req.settings_history else {
        if !req.system.is_empty() {
            out["instructions"] = json!(req.system.join("\n\n"));
        }
        reasoning(out, &req.model.model.0, req.effort);
        return Ok(Vec::new());
    };
    let mut changes = Vec::new();
    for (through, system) in crate::codec::periods(&history.systems, &req.system)? {
        let text = system.join("\n\n");
        if through > 0 {
            let text = format!(
                "Replace the previous developer instructions in full with the following:\n\n{text}"
            );
            changes.push((through, json!({"role":"developer","content":text})));
        } else if !text.is_empty() {
            changes.push((0, json!({"role":"developer","content":text})));
        }
    }
    for (through, &effort) in crate::codec::periods(&history.efforts, &req.effort)? {
        if through == 0 {
            reasoning(out, &req.model.model.0, effort);
        } else {
            let level = match effort.ok_or_else(invalid)? {
                Effort::Off if super::requires_reasoning(&req.model.model.0) => {
                    return Err(invalid());
                }
                Effort::Off => "none",
                e => e.label(),
            };
            changes.push((
                through,
                json!({"type":"configuration_update","reasoning":{"effort":level}}),
            ));
        }
    }
    if let Some(last) = changes.iter().map(|(n, _)| n).max()
        && *last > 0
        && *last
            > req
                .messages
                .iter()
                .filter(|m| m.role == Role::Assistant)
                .count()
    {
        return Err(invalid());
    }
    Ok(changes)
}

fn invalid() -> WireError {
    WireError::InvalidRequest("invalid Responses settings history".into())
}
