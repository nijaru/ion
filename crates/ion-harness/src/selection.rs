use std::sync::Arc;

use ion_agent::{CompactTool, Tool, ToolError};

use crate::{ChildEnv, code_exec_tool, file_search_tools, read_only_base_tools, stock_tools};

/// Launch-time authority for the stock coding harness, independent of the
/// provider. Approvals, if configured, cannot grant more than this access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    #[default]
    FullAccess,
    WorkspaceWrite,
    ReadOnly,
}

impl Access {
    /// Resolve the requested OS policy without silently falling back to host access.
    pub fn sandbox(self) -> Result<Option<ion_agent::HostPermissions>, ion_agent::RuntimeError> {
        use ion_agent::HostPermissions;
        match self {
            Self::FullAccess | Self::ReadOnly => Ok(None),
            Self::WorkspaceWrite if cfg!(target_os = "macos") => {
                Ok(Some(HostPermissions::Seatbelt))
            }
            Self::WorkspaceWrite if cfg!(target_os = "linux") => {
                Ok(Some(HostPermissions::LandlockSeccomp))
            }
            Self::WorkspaceWrite => Err(ion_agent::RuntimeError::InvalidConfig(
                "workspace-write requires macOS or Linux".into(),
            )),
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::FullAccess => "Full access · enabled tools run with host permissions",
            Self::WorkspaceWrite => {
                "Workspace write · sandboxed shell · native reads use host access"
            }
            Self::ReadOnly => "Read only · host reads · no shell or file changes",
        }
    }
}

impl std::str::FromStr for Access {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        serde::Deserialize::deserialize(serde::de::value::StrDeserializer::new(value))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ToolSelection<'a> {
    pub defaults: Option<&'a str>,
    pub tools: Option<&'a str>,
    pub exclude_tools: Option<&'a str>,
    pub no_tools: bool,
    /// CodingHarness::build installs the OS policy; selecting tools alone is not isolation.
    pub access: Access,
    pub compact: bool,
}

impl ToolSelection<'_> {
    /// An explicit allowlist or a launch flag targeting this tool wins over saved edits.
    pub fn locks(&self, tool: &str) -> bool {
        self.access == Access::ReadOnly
            || self.no_tools
            || (self.access == Access::WorkspaceWrite && restricted(tool))
            || self.tools.is_some_and(|raw| {
                !signed(raw) || names(raw).any(|s| s.trim_start_matches(['+', '-']) == tool)
            })
            || self
                .exclude_tools
                .is_some_and(|raw| names(raw).any(|s| s == tool))
    }
}

fn restricted(tool: &str) -> bool {
    matches!(tool, "subagent" | "web_search" | "web_fetch")
}

pub fn select_tools(
    env: ChildEnv,
    opts: ToolSelection<'_>,
    optional: Vec<Arc<dyn Tool>>,
) -> Result<Vec<Arc<dyn Tool>>, ToolError> {
    if opts.no_tools {
        return Ok(Vec::new());
    }
    let read_only = opts.access == Access::ReadOnly;
    if opts.access == Access::WorkspaceWrite
        && let Some(name) = opts.tools.and_then(|raw| {
            names(raw)
                .map(|n| n.trim_start_matches('+'))
                .find(|n| restricted(n))
        })
    {
        return Err(ToolError::InvalidArgs(format!(
            "{name} unavailable in workspace-write mode"
        )));
    }
    let defaults = opts
        .defaults
        .filter(|_| !read_only && opts.tools.is_none_or(signed));
    let custom = defaults.is_some() || opts.tools.is_some() || opts.exclude_tools.is_some();
    if !custom {
        return Ok(match opts.access {
            Access::ReadOnly => read_only_base_tools(),
            Access::WorkspaceWrite => crate::core_tools(env),
            Access::FullAccess => stock_tools(env),
        });
    }
    let (mut selected, extra) = if read_only {
        (read_only_base_tools(), stock_tools(env))
    } else {
        (stock_tools(env), file_search_tools())
    };

    // Resolve names once: spec() constructs a full JSON schema. The selected
    // instance wins for tools shared by both lists.
    let available: Vec<_> = selected
        .iter()
        .cloned()
        .chain(extra)
        .chain(code_exec_tool())
        .chain([Arc::new(CompactTool) as Arc<dyn Tool>])
        .chain(optional)
        .map(|tool| (tool.spec().name, tool))
        .collect();
    if let Some(raw) = defaults {
        apply(&mut selected, &available, raw, false)?;
    }
    if let Some(raw) = opts.tools {
        apply(&mut selected, &available, raw, read_only)?;
    }
    if let Some(raw) = opts.exclude_tools {
        for name in names(raw) {
            let tool = lookup(&available, name)?;
            selected.retain(|t| !Arc::ptr_eq(t, tool));
        }
    }
    if opts.access == Access::WorkspaceWrite {
        selected.retain(|tool| !restricted(&tool.spec().name));
    }
    Ok(selected)
}

fn lookup<'a>(
    available: &'a [(String, Arc<dyn Tool>)],
    name: &str,
) -> Result<&'a Arc<dyn Tool>, ToolError> {
    available
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, tool)| tool)
        .ok_or_else(|| ToolError::InvalidArgs(format!("tool unavailable: {name}")))
}

pub(crate) fn check_defaults(tokens: &[String]) -> std::io::Result<()> {
    let delta = tokens.iter().any(|raw| signed(raw));
    let entries = tokens
        .iter()
        .enumerate()
        .flat_map(|(i, raw)| raw.split(',').map(move |token| (i, token)));
    for (i, token) in entries {
        let raw = canonical_token(token.trim());
        let name = raw.strip_prefix(['+', '-']).unwrap_or(raw);
        let problem = if delta && name == raw {
            "use an allowlist or signed deltas, not both"
        } else if !matches!(
            name,
            "write"
                | "edit"
                | "bash"
                | "codemode"
                | "compact"
                | "subagent"
                | "web_search"
                | "web_fetch"
        ) && !crate::READ_ONLY.contains(&name)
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
    available: &[(String, Arc<dyn Tool>)],
    raw: &str,
    read_only: bool,
) -> Result<(), ToolError> {
    let delta = signed(raw);
    if !delta {
        selected.clear();
    }
    for name in names(raw) {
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
        let tool = lookup(available, name)?;
        if op == b'-' {
            selected.retain(|t| !Arc::ptr_eq(t, tool));
        } else if read_only && name != "compact" && !crate::READ_ONLY.contains(&name) {
            return Err(ToolError::InvalidArgs(format!(
                "tool unavailable in read-only mode: {name}"
            )));
        } else if !selected.iter().any(|t| Arc::ptr_eq(t, tool)) {
            selected.push(tool.clone());
        }
    }
    Ok(())
}

// Accept old presets and launch flags without advertising a second model tool.
pub(crate) fn canonical_token(token: &str) -> &str {
    match token {
        "code_exec" => "codemode",
        "+code_exec" => "+codemode",
        "-code_exec" => "-codemode",
        _ => token,
    }
}

fn names(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(canonical_token)
}
