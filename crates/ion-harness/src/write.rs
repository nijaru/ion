use std::path::PathBuf;

use ion_ai::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use ion_agent::{Tool, ToolContext, ToolFuture};

use super::{args, file, paths, spec, text};

#[derive(Debug, Clone, Default)]
pub struct WriteTool {
    root: PathBuf,
}

impl WriteTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self { root: cwd }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    content: String,
    base_digest: Option<String>,
}

impl Tool for WriteTool {
    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:write:v3", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "write",
            "Atomically create or overwrite a UTF-8 text file (creating parent directories as needed). Optional base_digest guards against concurrent edits.",
            json!({
                "path": {"type": "string"},
                "content": {"type": "string"},
                "base_digest": {"type": ["string", "null"], "description": "Use the hex value after sha256= from read to reject changes since that read."}
            }),
            &["path", "content"],
        )
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "file_path", "path");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            file::check_text_arg(&a.content)?;
            let path = paths::resolve(&self.root, &ctx.cwd, &a.path)?;
            let create_dirs = a.base_digest.is_none();
            file::mutate(path, create_dirs, ctx, move |f, ctx| {
                let base = a.base_digest.as_deref();
                f.publish(a.content.as_bytes(), base, &ctx.cancel)?;
                Ok(text(format!(
                    "Wrote {} bytes to {:?}.",
                    a.content.len(),
                    a.path
                )))
            })
            .await
        })
    }
}
