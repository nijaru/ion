use std::path::PathBuf;

use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use ion_runtime::{Tool, ToolContext, ToolFuture, spawn_blocking};

use super::{args, file::Target, path, spec, text};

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
    path: PathBuf,
    content: String,
    base_digest: Option<String>,
    #[serde(default)]
    unconditional: bool,
}

impl Tool for WriteTool {
    fn execution_identity(&self) -> String {
        format!(
            "{}:v1:{:?}",
            std::any::type_name::<Self>(),
            self.root.as_os_str().as_encoded_bytes()
        )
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
            let path = path(&self.root, &ctx, &a.path);
            spawn_blocking(move || {
                let f = Target::lock(&path, true, &ctx.cancel)?;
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
