use serde_json::{Value, json};

use crate::{Request, Role, WireError};

use super::reasoning;

pub(super) fn encode(req: &Request, out: &mut Value) -> Result<Vec<(usize, Value)>, WireError> {
    let Some(history) = &req.response_history else {
        if !req.system.is_empty() {
            out["instructions"] = json!(req.system.join("\n\n"));
        }
        if let Some(e) = req.effort {
            out["reasoning"] = reasoning(e);
        }
        return Ok(Vec::new());
    };
    let mut changes = Vec::new();
    let mut through = 0;
    for (end, system) in history
        .systems
        .iter()
        .map(|(n, s)| (*n, s))
        .chain([(usize::MAX, &req.system)])
    {
        if end <= through {
            return Err(invalid());
        }
        let text = system.join("\n\n");
        if through > 0 {
            let text = format!(
                "Replace the previous developer instructions in full with the following:\n\n{text}"
            );
            changes.push((through, json!({"role":"developer","content":text})));
        } else if !text.is_empty() {
            changes.push((0, json!({"role":"developer","content":text})));
        }
        through = end;
    }
    through = 0;
    for (end, effort) in history
        .efforts
        .iter()
        .copied()
        .chain([(usize::MAX, req.effort)])
    {
        if end <= through {
            return Err(invalid());
        }
        if through == 0 {
            if let Some(e) = effort {
                out["reasoning"] = reasoning(e);
            }
        } else {
            let e = effort.ok_or_else(invalid)?;
            changes.push((
                through,
                json!({"type":"configuration_update","reasoning":{"effort":e.label()}}),
            ));
        }
        through = end;
    }
    changes.sort_by_key(|(n, _)| *n);
    if let Some((last, _)) = changes.last()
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
