//! Frozen interpretation of records written before call facts existed. Never
//! consult the current catalog or apply these heuristics to explicit facts.
use serde_json::Value;

use super::{ToolFacts, bounded_target, single_line_target};

fn paths(tool: &str, args: &Value) -> Vec<String> {
    let extra = (tool == "edit")
        .then(|| args.get("additional_files")?.as_array())
        .flatten();
    std::iter::once(args)
        .chain(extra.into_iter().flatten())
        .filter_map(|a| a.get("path")?.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

// History gave control IDs precedence over commands for operator drafts, but
// not for assistant targets. Both can occur in a rejected proposal.
pub(super) fn operator(tool: &str, args: &Value) -> ToolFacts {
    if tool != "bash" {
        return ToolFacts::Other;
    }
    let Some(id) = args["command_id"].as_str() else {
        return args["command"]
            .as_str()
            .map_or(ToolFacts::Other, |cmd| ToolFacts::Command(cmd.into()));
    };
    let verb = match args["stdin"].as_str() {
        Some("") => "close input",
        Some(_) => "send input",
        None if args["stop"] == true => "request stop",
        None => "collect",
    };
    let action = if args["stop"] == true {
        "stop"
    } else if args["stdin"].is_string() {
        "send input"
    } else if args["yield_ms"].as_u64() == Some(0) {
        "poll"
    } else {
        "wait for"
    };
    ToolFacts::Control {
        id: id.into(),
        target: format!(
            "{action} {}",
            bounded_target(id.trim()).replace(['\r', '\n'], "↵")
        ),
        operator_label: format!("Command {id} · {verb}"),
    }
}

pub(crate) fn facts(tool: &str, args: &Value) -> ToolFacts {
    let text = |key: &str| args.get(key)?.as_str();
    let keys: &[&str] = match tool {
        "bash" => {
            return text("command").map_or_else(
                || operator(tool, args),
                |cmd| ToolFacts::Command(cmd.into()),
            );
        }
        "grep" | "find" => {
            let Some(pattern) = text("pattern") else {
                return ToolFacts::Other;
            };
            return ToolFacts::Label(match text("path") {
                None | Some("" | ".") => single_line_target(pattern),
                Some(path) => single_line_target(&format!(
                    "{} in {}",
                    bounded_target(pattern),
                    bounded_target(path)
                )),
            });
        }
        "read" | "ls" => {
            return ToolFacts::Read {
                paths: paths(tool, args),
                label: None,
            };
        }
        "edit" | "write" => return ToolFacts::Change(paths(tool, args)),
        "subagent" => &["action", "label", "prompt", "resume"],
        _ => &["path", "file_path", "command", "query", "url", "name"],
    };
    keys.iter()
        .filter_map(|key| text(key))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .and_then(|s| s.lines().next())
        .map_or(ToolFacts::Other, |s| ToolFacts::Label(bounded_target(s)))
}

// The old checkpoint selected verdicts independently of display labels.
pub(super) fn observation(tool: &str, args: &Value, nested: bool) -> ToolFacts {
    match tool {
        "codemode" => ToolFacts::Group,
        "bash" if nested => ToolFacts::Command(String::new()),
        "bash" => facts(tool, args),
        "read" | "ls" | "grep" | "find" => ToolFacts::Read {
            paths: paths(tool, args),
            label: None,
        },
        "edit" | "write" if args["path"].is_string() => {
            let mut targets = paths(tool, args);
            // Even an empty primary argument produced a verdict on rejected calls.
            if args["path"] == "" {
                targets.insert(0, String::new());
            }
            ToolFacts::Change(targets)
        }
        _ => ToolFacts::Other,
    }
}

pub(crate) const REPORT_TOOL: &str = "subagent";

pub(crate) fn preview(tool: &str, view: &str) -> Option<String> {
    if tool != REPORT_TOOL {
        return None;
    }
    let out = serde_json::from_str::<Value>(view).ok()?;
    let text = out.get("text")?.as_str()?;
    Some(
        [
            out.get("error").and_then(Value::as_str),
            Some(text),
            out.get("outcome").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n"),
    )
}
