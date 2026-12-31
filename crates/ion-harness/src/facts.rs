//! Describe normalized proposals without assuming they passed validation.
use ion_session::{
    ToolEvidence, ToolFacts,
    transcript::{bounded_target, single_line_target},
};
use serde_json::Value;

pub fn paths<'a>(files: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    files
        .into_iter()
        .take(ToolEvidence::MAX_FILES)
        .filter_map(|file| file.get("path")?.as_str())
        .filter(|path| !path.is_empty() && path.len() <= ToolEvidence::MAX_PATH)
        .map(str::to_owned)
        .collect()
}

pub fn read(args: &Value) -> ToolFacts {
    ToolFacts::Read {
        paths: paths([args]),
        label: None,
    }
}

pub fn search(args: &Value) -> ToolFacts {
    let label = args.get("pattern").and_then(Value::as_str).map(|pattern| {
        match args.get("path").and_then(Value::as_str) {
            None | Some("" | ".") => single_line_target(pattern),
            Some(path) => single_line_target(&format!(
                "{} in {}",
                bounded_target(pattern),
                bounded_target(path)
            )),
        }
    });
    ToolFacts::Read {
        paths: if args["path"].is_null() {
            vec![".".into()]
        } else {
            paths([args])
        },
        label,
    }
}

pub fn label(args: &Value, keys: &[&str]) -> ToolFacts {
    keys.iter()
        .filter_map(|key| args.get(*key)?.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .and_then(|s| s.lines().next())
        .map_or(ToolFacts::Other, |s| ToolFacts::Label(bounded_target(s)))
}
