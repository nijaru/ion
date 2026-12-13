use std::sync::Arc;

use ion_runtime::{CompactTool, Tool, ToolError};

use crate::{ChildEnv, base_tools_with_env, read_only_tools};

#[derive(Debug, Clone, Copy, Default)]
pub struct ToolSelection<'a> {
    pub defaults: Option<&'a str>,
    pub tools: Option<&'a str>,
    pub exclude_tools: Option<&'a str>,
    pub no_tools: bool,
    pub read_only: bool,
    pub compact: bool,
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
    let compact: Arc<dyn Tool> = Arc::new(CompactTool);
    if opts.compact {
        selected.push(compact.clone());
    }
    available.push(compact);
    available.extend(optional);
    if !opts.read_only
        && opts.tools.is_none_or(signed)
        && let Some(raw) = opts.defaults
    {
        apply(&mut selected, &available, raw, false)?;
    }
    if let Some(raw) = opts.tools {
        apply(&mut selected, &available, raw, opts.read_only)?;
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

pub(crate) fn check_defaults(tokens: &[String]) -> std::io::Result<()> {
    let delta = tokens.iter().any(|raw| signed(raw));
    let entries = tokens
        .iter()
        .enumerate()
        .flat_map(|(i, raw)| raw.split(',').map(move |token| (i, token)));
    for (i, token) in entries {
        let raw = token.trim();
        let name = raw.strip_prefix(['+', '-']).unwrap_or(raw);
        let problem = if delta && name == raw {
            "use an allowlist or signed deltas, not both"
        } else if !matches!(name, "write" | "edit" | "bash" | "compact" | "subagent")
            && !crate::READ_ONLY.contains(&name)
        {
            "unknown tool"
        } else {
            continue;
        };
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("default_tools[{i}]: {token:?}: {problem}"),
        ));
    }
    Ok(())
}

fn signed(raw: &str) -> bool {
    names(raw).any(|s| s.starts_with(['+', '-']))
}

fn apply(
    selected: &mut Vec<Arc<dyn Tool>>,
    available: &[Arc<dyn Tool>],
    raw: &str,
    read_only: bool,
) -> Result<(), ToolError> {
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
        } else if read_only && name != "compact" && !crate::READ_ONLY.contains(&name) {
            return Err(ToolError::InvalidArgs(format!(
                "tool unavailable in read-only mode: {name}"
            )));
        } else if !selected.iter().any(|tool| tool.spec().name == name) {
            selected.push(tool.clone());
        }
    }
    Ok(())
}

fn names(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty())
}
