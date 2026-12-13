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
        crate::root_identity("ion-coding:find:v3", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "find",
            "Find files by glob and return relative paths. Lowercase patterns ignore case. A pattern without / matches file names at any depth.",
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
                let pattern = std::path::Path::new(&a.pattern);
                // The walker canonicalizes its root for ignore rules. A glob can
                // still name the original directory (e.g. /tmp on macOS).
                let base = pattern
                    .is_absolute()
                    .then(|| path.components().collect::<PathBuf>());
                let glob = Glob::find(&posix(pattern))
                    .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
                let mut out = Output::new(ctx.byte_budget, a.limit, 1000)?;
                let skipped = walk(&path, &ctx.cancel, |file, rel| {
                    let name = posix(rel);
                    let matched = match &base {
                        Some(base) => {
                            glob.matches(&posix(file))
                                || (file != path && glob.matches(&posix(&base.join(rel))))
                        }
                        None => glob.matches(&name),
                    };
                    Ok(!matched || out.push(&name))
                })?;
                Ok(out.finish_search("(no files found)", skipped))
            })
            .await
        })
    }
}
