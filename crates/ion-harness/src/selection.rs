use std::sync::Arc;

use ion_agent::{CompactTool, Tool, ToolError};

use crate::{
    BashTool, ChildEnv, EditTool, FindTool, GrepTool, LsTool, ReadTool, WebTool, WriteTool,
};

// Presets share constructors, not tool instances or generated schemas.
#[derive(Clone, Copy)]
struct Builtin {
    name: &'static str,
    build: fn(&ChildEnv) -> Arc<dyn Tool>,
}

const fn tool(name: &'static str, build: fn(&ChildEnv) -> Arc<dyn Tool>) -> Builtin {
    Builtin { name, build }
}

const READ: Builtin = tool("read", |_| Arc::new(ReadTool::default()));
const WRITE: Builtin = tool("write", |_| Arc::new(WriteTool::default()));
const EDIT: Builtin = tool("edit", |_| Arc::new(EditTool::default()));
const BASH: Builtin = tool("bash", |env| {
    Arc::new(BashTool::with_env(Default::default(), env.clone()))
});
const GREP: Builtin = tool("grep", |_| Arc::new(GrepTool::default()));
const FIND: Builtin = tool("find", |_| Arc::new(FindTool::default()));
const LS: Builtin = tool("ls", |_| Arc::new(LsTool::default()));
#[cfg(feature = "code-mode")]
const CODE: Builtin = tool("codemode", |_| {
    Arc::new(crate::code_mode::CodeExecTool::default())
});

const STOCK: &[Builtin] = &[
    READ,
    WRITE,
    EDIT,
    BASH,
    tool("web_search", |_| Arc::new(WebTool::Search)),
    tool("web_fetch", |_| Arc::new(WebTool::Fetch)),
];
const SEARCH: &[Builtin] = &[GREP, FIND, LS];
const EXTRA: &[Builtin] = &[
    tool("compact", |_| Arc::new(CompactTool)),
    #[cfg(feature = "code-mode")]
    CODE,
];

pub const FILE_SEARCH: &[&str] = &[GREP.name, FIND.name, LS.name];
const READ_ONLY: &[Builtin] = &[
    READ,
    GREP,
    FIND,
    LS,
    #[cfg(feature = "code-mode")]
    CODE,
];

pub(crate) fn read_only_names() -> impl Iterator<Item = &'static str> {
    READ_ONLY.iter().map(|tool| tool.name)
}

pub(crate) fn stock_names() -> impl Iterator<Item = &'static str> {
    STOCK.iter().map(|b| b.name)
}

fn builtin(name: &str) -> Option<&'static Builtin> {
    STOCK
        .iter()
        .chain(SEARCH)
        .chain(EXTRA)
        .find(|b| b.name == name)
}

fn build(preset: &[Builtin], env: &ChildEnv) -> Vec<Arc<dyn Tool>> {
    preset.iter().map(|b| (b.build)(env)).collect()
}

pub fn tools() -> Vec<Arc<dyn Tool>> {
    tools_with_env(ChildEnv::default())
}

pub fn tools_with_env(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    #[cfg(feature = "code-mode")]
    {
        let mut tools = base_tools_with_env(env);
        tools.push((CODE.build)(&ChildEnv::default()));
        tools
    }
    #[cfg(not(feature = "code-mode"))]
    base_tools_with_env(env)
}

pub fn base_tools_with_env(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    build(&[READ, GREP, FIND, WRITE, EDIT, BASH], &env)
}

pub fn file_search_tools() -> Vec<Arc<dyn Tool>> {
    build(SEARCH, &ChildEnv::default())
}

pub fn read_only_tools() -> Vec<Arc<dyn Tool>> {
    build(READ_ONLY, &ChildEnv::default())
}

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
    let mut selected = if read_only {
        std::iter::once(READ.name)
            .chain(FILE_SEARCH.iter().copied())
            .collect()
    } else {
        stock_names().collect()
    };
    // Only consult the supplied registry for names outside the builtins.
    let optional = std::cell::LazyCell::new(|| {
        optional
            .into_iter()
            .map(|tool| (tool.spec().name, tool))
            .collect::<Vec<_>>()
    });
    let external = |name: &str| optional.iter().find(|(n, _)| n == name).map(|(_, t)| t);
    let check = |name: &str| {
        if builtin(name).is_some() || external(name).is_some() {
            Ok(())
        } else {
            Err(unavailable(name))
        }
    };
    for raw in defaults.into_iter().chain(opts.tools) {
        apply(&mut selected, raw, read_only, &check)?;
    }
    if let Some(raw) = opts.exclude_tools {
        for name in names(raw) {
            check(name)?;
            selected.retain(|&n| n != name);
        }
    }
    selected
        .into_iter()
        .filter(|&name| opts.compact || name != "compact")
        .filter(|&name| opts.access != Access::WorkspaceWrite || !restricted(name))
        .map(|name| match builtin(name) {
            Some(b) => Ok((b.build)(&env)),
            None => external(name).cloned().ok_or_else(|| unavailable(name)),
        })
        .collect()
}

fn unavailable(name: &str) -> ToolError {
    ToolError::InvalidArgs(format!("tool unavailable: {name}"))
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
        } else if builtin(name).is_none() && !matches!(name, "codemode" | "subagent") {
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

fn apply<'a>(
    selected: &mut Vec<&'a str>,
    raw: &'a str,
    read_only: bool,
    check: &impl Fn(&str) -> Result<(), ToolError>,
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
        check(name)?;
        if op == b'-' {
            selected.retain(|&n| n != name);
        } else if read_only && name != "compact" && !read_only_names().any(|n| n == name) {
            return Err(ToolError::InvalidArgs(format!(
                "tool unavailable in read-only mode: {name}"
            )));
        } else if !selected.contains(&name) {
            selected.push(name);
        }
    }
    Ok(())
}

fn names(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_names_match_unique_runtime_identities() {
        let mut names = std::collections::HashSet::new();
        for tool in STOCK.iter().chain(SEARCH).chain(EXTRA) {
            assert!(names.insert(tool.name));
            assert_eq!((tool.build)(&ChildEnv::default()).spec().name, tool.name);
        }
    }

    #[test]
    fn builtin_selection_does_not_inspect_or_substitute_optional_tools() {
        struct Unused;
        impl Tool for Unused {
            fn spec(&self) -> ion_agent::ToolSpec {
                panic!("builtin selection inspected the optional registry")
            }

            fn execute(
                &self,
                _: serde_json::Value,
                _: ion_agent::ToolContext,
            ) -> ion_agent::ToolFuture<'_> {
                unreachable!()
            }
        }

        let opts = ToolSelection {
            access: Access::ReadOnly,
            tools: Some("+find,-ls"),
            exclude_tools: Some("grep"),
            ..Default::default()
        };
        let tools = select_tools(ChildEnv::default(), opts, vec![Arc::new(Unused)]).unwrap();
        assert_eq!(
            tools.iter().map(|t| t.spec().name).collect::<Vec<_>>(),
            ["read", "find"]
        );
    }
}
