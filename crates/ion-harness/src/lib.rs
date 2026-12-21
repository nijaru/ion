//! File and shell tools for the Ion runtime.

pub mod auth;
mod bash;
mod child_env;
#[cfg(feature = "code-mode")]
pub mod code_mode;
pub mod config;
mod edit;
mod file;
pub mod find;
pub mod grep;
mod harness;
pub use harness::CodingHarness;
pub mod instructions;
pub mod ls;
pub mod mcp;
mod object;
pub mod paths;
#[cfg(unix)]
mod process_watch;
pub mod prompt;
mod read;
pub mod resources;
mod sandbox;
mod search;
mod selection;
pub mod skills;
pub mod subagent;
mod web;
pub mod worktree;
mod write;
pub use web::WebTool;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_ai::ToolSpec;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use ion_agent::{Tool, ToolContext, ToolError, ToolOutput};

pub use bash::BashTool;
pub use child_env::ChildEnv;
pub use edit::EditTool;
pub use find::FindTool;
pub use grep::GrepTool;
pub use ls::LsTool;
pub use read::{ReadTool, image::image_mime};
pub use search::workspace_files;
pub use selection::{Access, ToolSelection, select_tools};
pub use subagent::{RouteResolver, SubagentTool};
pub use write::WriteTool;

// A delegated child may write files. Keep exploration separate from the
// shared parallel group used by subagents and third-party tools.
const FILE_READS: &str = "ion-coding:file-reads";

const CAP: usize = 50 * 1024;
const READ_ONLY: &[&str] = &[
    "read",
    "grep",
    "find",
    "ls",
    #[cfg(feature = "code-mode")]
    "codemode",
];

pub fn tools() -> Vec<Arc<dyn Tool>> {
    tools_with_env(ChildEnv::default())
}

fn code_exec_tool() -> Option<Arc<dyn Tool>> {
    #[cfg(feature = "code-mode")]
    {
        Some(Arc::new(code_mode::CodeExecTool::default()))
    }
    #[cfg(not(feature = "code-mode"))]
    {
        None
    }
}

pub fn tools_with_env(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    let mut tools = base_tools_with_env(env);
    tools.extend(code_exec_tool());
    tools
}

pub fn base_tools_with_env(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    let mut tools = core_tools(env);
    let search: [Arc<dyn Tool>; 2] = [Arc::new(GrepTool::default()), Arc::new(FindTool::default())];
    tools.splice(1..1, search);
    tools
}

fn stock_tools(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    let mut tools = core_tools(env);
    tools.push(Arc::new(WebTool::Search));
    tools.push(Arc::new(WebTool::Fetch));
    tools
}

fn core_tools(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool::default()),
        Arc::new(WriteTool::default()),
        Arc::new(EditTool::default()),
        Arc::new(BashTool::with_env(PathBuf::new(), env)),
    ]
}

pub const FILE_SEARCH: &[&str] = &["grep", "find", "ls"];

pub fn file_search_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(GrepTool::default()),
        Arc::new(FindTool::default()),
        Arc::new(LsTool::default()),
    ]
}

fn read_only_base_tools() -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(ReadTool::default())];
    tools.extend(file_search_tools());
    tools
}

pub fn read_only_tools() -> Vec<Arc<dyn Tool>> {
    let mut tools = read_only_base_tools();
    tools.extend(code_exec_tool());
    tools
}

fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }),
    }
}

fn path(cwd: &Path, ctx: &ToolContext, name: &Path) -> PathBuf {
    ctx.cwd.join(cwd).join(name)
}

fn root_identity(id: &str, root: &Path) -> String {
    if root.as_os_str().is_empty() {
        id.into()
    } else {
        format!(
            "{id}:root:{:x}",
            Sha256::digest(root.as_os_str().as_encoded_bytes())
        )
    }
}

fn text(model_view: String) -> ToolOutput {
    ToolOutput {
        model_view,
        ..ToolOutput::default()
    }
}

// Accept Pi spellings on fresh calls. Leave duplicates intact so strict
// schema validation rejects ambiguity rather than choosing a value.
fn rename_arg(args: &mut Value, from: &str, to: &str) {
    if let Some(map) = args.as_object_mut()
        && !map.contains_key(to)
        && let Some(value) = map.remove(from)
    {
        map.insert(to.into(), value);
    }
}

fn args<A: serde::de::DeserializeOwned>(value: Value) -> Result<A, ToolError> {
    serde_json::from_value(value).map_err(|err| ToolError::InvalidArgs(err.to_string()))
}
