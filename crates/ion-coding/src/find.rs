use std::path::PathBuf;

use ion_core::ReplayPolicy;
use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, spawn_blocking};
use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    args, paths,
    search::{Glob, Output, posix, walk},
    spec,
};

#[derive(Debug, Clone, Default)]
pub struct FindTool {
    root: PathBuf,
}

impl FindTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self { root: cwd }
    }
}

#[derive(Deserialize)]
struct Args {
    pattern: String,
    path: Option<String>,
    limit: Option<usize>,
}

impl Tool for FindTool {
    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:find:v2", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "find",
            "Find files by glob pattern and return relative paths.",
            json!({
                "pattern": {"type": "string"},
                "path": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1}
            }),
            &["pattern"],
        )
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Idempotent
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let root = self.root.clone();
            spawn_blocking(move || {
                let path = paths::resolve_read(&root, &ctx.cwd, a.path.as_deref().unwrap_or("."))?;
                let glob =
                    Glob::new(&a.pattern).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
                let mut out = Output::new(ctx.byte_budget, a.limit, 1000)?;
                walk(&path, true, &ctx.cancel, |_, rel| {
                    let rel = posix(rel);
                    Ok(!glob.matches(&rel) || out.push(&rel))
                })?;
                Ok(out.finish("(no files found)"))
            })
            .await
        })
    }
}
