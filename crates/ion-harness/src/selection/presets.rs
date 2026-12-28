use std::sync::Arc;

use ion_agent::{CompactTool, Tool};

use crate::{
    BashTool, ChildEnv, EditTool, FindTool, GrepTool, LsTool, ReadTool, WebTool, WriteTool,
};

type BuildTool = fn(&ChildEnv) -> Arc<dyn Tool>;

// Presets share constructors, not tool instances or generated schemas.
#[derive(Clone, Copy)]
struct Builtin {
    name: &'static str,
    build: BuildTool,
}

const fn tool(name: &'static str, build: BuildTool) -> Builtin {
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
    tool("compact", |_| Arc::new(CompactTool)),
];
const SEARCH: &[Builtin] = &[GREP, FIND, LS];
const EXTRA: &[Builtin] = &[
    tool("message", |_| Arc::new(crate::MessageTool)),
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

pub(super) fn read_only_defaults() -> impl Iterator<Item = &'static str> {
    std::iter::once(READ.name).chain(FILE_SEARCH.iter().copied())
}

pub(crate) fn read_only_names() -> impl Iterator<Item = &'static str> {
    READ_ONLY.iter().map(|tool| tool.name)
}

pub(crate) fn child_defaults(has: impl Fn(&str) -> bool) -> impl Iterator<Item = &'static str> {
    read_only_names()
        .chain(["message"])
        .filter(move |name| has(name))
}

pub(crate) fn stock_names() -> impl Iterator<Item = &'static str> {
    STOCK.iter().map(|b| b.name)
}

pub(super) fn builtin(name: &str) -> Option<BuildTool> {
    STOCK
        .iter()
        .chain(SEARCH)
        .chain(EXTRA)
        .find(|b| b.name == name)
        .map(|b| b.build)
}

pub fn builtin_tools(env: &ChildEnv, names: &[&str]) -> Option<Vec<Arc<dyn Tool>>> {
    names
        .iter()
        .map(|name| builtin(name).map(|build| build(env)))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_delegation_does_not_grant_discovery() {
        let mut tools = stock_names().chain(["subagent"]).collect::<Vec<_>>();
        let defaults =
            |tools: &[&str]| child_defaults(|name| tools.contains(&name)).collect::<Vec<_>>();
        assert_eq!(defaults(&tools), ["read"]);
        tools.extend(FILE_SEARCH);
        assert_eq!(defaults(&tools), ["read", "grep", "find", "ls"]);
    }

    #[test]
    fn preset_names_match_unique_runtime_identities() {
        let mut names = std::collections::HashSet::new();
        for tool in STOCK.iter().chain(SEARCH).chain(EXTRA) {
            assert!(names.insert(tool.name));
            assert_eq!((tool.build)(&ChildEnv::default()).spec().name, tool.name);
        }
    }
}
