//! File and shell tools for the Ion runtime.

pub mod auth;
mod bash;
mod child_env;
#[cfg(feature = "code-mode")]
pub mod code_mode;
pub mod completion;
pub mod config;
mod edit;
mod facts;
mod file;
pub mod find;
mod frontmatter;
pub mod grep;
mod harness;
pub use harness::CodingHarness;
pub mod instructions;
pub mod ls;
pub mod mcp;
mod object;
pub mod paths;
pub mod prompt;
mod read;
pub mod resources;
pub mod routes;
mod sandbox;
mod search;
mod selection;
mod session_target;
pub use session_target::SessionTarget;
mod ask;
pub use ask::{AskTool, ReviewBash};
mod message;
pub mod skills;
pub use message::MessageTool;
pub mod subagent;
pub mod templates;
mod web;
pub mod worktree;
mod write;
pub use web::{SearchModels, SearchStatus, SearchTarget, WebTools};

use std::path::{Path, PathBuf};

use ion_ai::ToolSpec;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use ion_agent::{ToolContext, ToolError, ToolOutput};

pub use bash::BashTool;
#[cfg(unix)]
pub use bash::guard::init_shell_supervisor;
pub use child_env::ChildEnv;
pub use edit::EditTool;
pub use find::FindTool;
pub use grep::GrepTool;
pub use ion_agent::{SubagentModelInfo, SubagentRoutes};
pub use ls::LsTool;
pub use read::{ReadTool, image::image_mime};
pub use search::{FileMatches, workspace_files};
pub use selection::{
    Access, FILE_SEARCH, ToolSelection, base_tools_with_env, builtin_tools, file_search_tools,
    read_only_tools, select_tools, tools, tools_with_env,
};
pub use subagent::SubagentTool;
pub use write::WriteTool;

// A delegated child may write files. Keep exploration separate from the
// shared parallel group used by subagents and third-party tools.
const FILE_READS: &str = "ion-coding:file-reads";

const CAP: usize = 50 * 1024;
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
