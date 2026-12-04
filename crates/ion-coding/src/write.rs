use std::path::PathBuf;

use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use ion_runtime::{Tool, ToolContext, ToolFuture};

use super::{args, file::mutate, paths, spec, text};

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
struct Args {
    path: String,
    content: String,
    base_digest: Option<String>,
    #[serde(default)]
    unconditional: bool,
}

impl Tool for WriteTool {
    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:write:v1", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "write",
            "Atomically write UTF-8 text. Overwriting requires the current SHA-256 or unconditional=true.",
            json!({
                "path": {"type": "string"},
                "content": {"type": "string"},
                "base_digest": {"type": ["string", "null"]},
                "unconditional": {"type": "boolean"}
            }),
            &["path", "content"],
        )
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let path = paths::resolve(&self.root, &ctx.cwd, &a.path);
            mutate(path, true, ctx.cancel.clone(), move |f| {
                let base = a.base_digest.as_deref();
                f.publish(
                    a.content.as_bytes(),
                    !a.unconditional && base.is_none(),
                    base,
                    &ctx.cancel,
                )?;
                Ok(text(format!("Wrote {} bytes.", a.content.len())))
            })
            .await
        })
    }
}
