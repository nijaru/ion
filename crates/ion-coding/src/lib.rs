//! File and shell tools for the Ion runtime.

mod bash;
pub mod config;
mod edit;
mod file;
pub mod instructions;
mod read;
mod write;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use ion_wire::ToolSpec;
use serde_json::{Value, json};

use ion_runtime::{Tool, ToolContext, ToolError, ToolOutput};

pub use bash::BashTool;
pub use edit::EditTool;
pub use read::ReadTool;
pub use write::WriteTool;

const CAP: usize = 50 * 1024;

pub fn tools(cwd: PathBuf) -> Vec<Arc<dyn Tool>> {
    tools_with_scrub_env(cwd, Vec::new())
}

pub fn tools_with_scrub_env(cwd: PathBuf, scrub_env: Vec<String>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool::new(cwd.clone())),
        Arc::new(WriteTool::new(cwd.clone())),
        Arc::new(EditTool::new(cwd.clone())),
        Arc::new(BashTool::with_scrub_env(cwd, scrub_env)),
    ]
}

pub fn read_only_tools(cwd: PathBuf) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(ReadTool::new(cwd))]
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
