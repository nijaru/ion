//! File and shell tools for the Ion runtime.

mod bash;
mod child_env;
pub mod code_mode;
pub mod config;
mod edit;
mod file;
pub mod instructions;
pub mod mcp;
mod read;
pub mod subagent;
mod write;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_wire::ToolSpec;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use ion_runtime::{Tool, ToolContext, ToolError, ToolOutput};

pub use bash::BashTool;
pub use child_env::ChildEnv;
pub use edit::EditTool;
pub use read::ReadTool;
pub use subagent::{RouteResolver, SubagentTool};
pub use write::WriteTool;

const CAP: usize = 50 * 1024;

pub fn tools() -> Vec<Arc<dyn Tool>> {
    tools_with_env(ChildEnv::default())
}

pub fn tools_with_env(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    let tools = base_tools_with_env(env);
    #[cfg(feature = "code-mode")]
    let tools = {
        let mut tools = tools;
        let code =
            code_mode::CodeExecTool::default().with_tools(tools.iter().map(|tool| tool.spec()));
        tools.push(Arc::new(code));
        tools
    };
    tools
}

pub fn base_tools_with_env(env: ChildEnv) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool::default()),
        Arc::new(WriteTool::default()),
        Arc::new(EditTool::default()),
        Arc::new(BashTool::with_env(PathBuf::new(), env)),
    ]
}

pub fn read_only_tools() -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(ReadTool::default())]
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

fn args<A: serde::de::DeserializeOwned>(value: Value) -> Result<A, ToolError> {
    serde_json::from_value(value)
        .map_err(|_| ToolError::InvalidArgs("invalid tool arguments".into()))
}
