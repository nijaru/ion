use std::sync::Arc;

use ion_runtime::{Tool, ToolError};

use crate::{ChildEnv, base_tools_with_env, read_only_tools};

#[derive(Debug, Clone, Copy, Default)]
pub struct ToolSelection<'a> {
    pub tools: Option<&'a str>,
    pub exclude_tools: Option<&'a str>,
    pub no_tools: bool,
    pub read_only: bool,
}

pub fn select_tools(
    env: ChildEnv,
    opts: ToolSelection<'_>,
    optional: Vec<Arc<dyn Tool>>,
) -> Result<Vec<Arc<dyn Tool>>, ToolError> {
    if opts.no_tools {
        return Ok(Vec::new());
    }
    let read_only = read_only_tools();
    let base = base_tools_with_env(env);
    let mut selected = if opts.read_only {
        read_only.clone()
    } else {
        base.clone()
    };
    let mut available = read_only;
    available.extend(base.into_iter().filter(|tool| tool.spec().name != "read"));
    available.extend(optional);
    if let Some(raw) = opts.tools {
        let names: Vec<_> = names(raw).collect();
        let delta = names.iter().any(|s| s.starts_with(['+', '-']));
        if !delta {
            selected.clear();
        }
        for name in names {
            let (op, name) = if delta {
                match name.as_bytes() {
                    [op @ (b'+' | b'-'), ..] => (*op, &name[1..]),
                    _ => {
                        return Err(ToolError::InvalidArgs(
                            "tool selection must use an allowlist or signed deltas".into(),
                        ));
                    }
                }
            } else {
                (b'+', name)
            };
            let tool = available
                .iter()
                .find(|tool| tool.spec().name == name)
                .ok_or_else(|| ToolError::InvalidArgs(format!("tool unavailable: {name}")))?;
            if op == b'-' {
                selected.retain(|tool| tool.spec().name != name);
            } else if opts.read_only && name != "compact" && !crate::READ_ONLY.contains(&name) {
                return Err(ToolError::InvalidArgs(format!(
                    "tool unavailable in read-only mode: {name}"
                )));
            } else if !selected.iter().any(|tool| tool.spec().name == name) {
                selected.push(tool.clone());
            }
        }
    }
    if let Some(raw) = opts.exclude_tools {
        for name in names(raw) {
            if !available.iter().any(|tool| tool.spec().name == name) {
                return Err(ToolError::InvalidArgs(format!("tool unavailable: {name}")));
            }
            selected.retain(|tool| tool.spec().name != name);
        }
    }
    Ok(selected)
}

fn names(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty())
}
