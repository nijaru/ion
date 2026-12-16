mod matching;

use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

use ion_ai::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use ion_agent::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};

use self::matching::{Edit, replace};
use super::{
    args,
    file::{self, Target, mutate},
    paths, spec, text,
};

#[derive(Debug, Clone, Default)]
pub struct EditTool {
    root: PathBuf,
}

impl EditTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self { root: cwd }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    edits: Vec<Edit>,
    base_digest: Option<String>,
}

impl Tool for EditTool {
    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:edit:v3", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        // Advertise only the multi-hunk `edits` shape so models never pass conflicting fields.
        spec(
            "edit",
            "Replace unique, non-overlapping text blocks in the original file in one atomic edit.",
            json!({
                "path": {"type": "string"},
                "edits": {
                    "type": "array", "minItems": 1, "items": {
                        "type": "object",
                        "properties": {"old_text": {"type": "string", "minLength": 1}, "new_text": {"type": "string"}},
                        "required": ["old_text", "new_text"],
                        "additionalProperties": false
                    }
                },
                "base_digest": {"type": ["string", "null"], "description": "Use the hex value after sha256= from read to reject changes since that read."}
            }),
            &["path", "edits"],
        )
    }

    fn prepare_args(&self, val: &mut Value) {
        fn fields(edit: &mut Value) {
            crate::rename_arg(edit, "oldText", "old_text");
            crate::rename_arg(edit, "newText", "new_text");
        }
        fields(val);
        let Some(map) = val.as_object_mut() else {
            return;
        };
        if let Some(edits) = map.get_mut("edits") {
            // Leave conflicting top-level fields for strict validation to reject.
            if let Some(s) = edits.as_str()
                && let Ok(parsed @ (Value::Array(_) | Value::Object(_))) = serde_json::from_str(s)
            {
                *edits = parsed;
            }
            if edits.is_object() {
                *edits = Value::Array(vec![edits.take()]);
            }
            if let Some(items) = edits.as_array_mut() {
                items.iter_mut().for_each(fields);
            }
        } else if map.contains_key("old_text") || map.contains_key("new_text") {
            let mut edit = serde_json::Map::new();
            for key in ["old_text", "new_text"] {
                if let Some(value) = map.remove(key) {
                    edit.insert(key.to_owned(), value);
                }
            }
            map.insert("edits".into(), Value::Array(vec![Value::Object(edit)]));
        }
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            for edit in &a.edits {
                file::check_text_arg(&edit.new_text)?;
            }
            let path = paths::resolve(&self.root, &ctx.cwd, &a.path)?;
            mutate(path, false, ctx.cancel.clone(), move |f| edit(f, a, ctx)).await
        })
    }
}

fn edit(f: Target, a: Args, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
    if a.edits.is_empty() {
        return Err(ToolError::InvalidArgs(
            "edits must contain at least one replacement".into(),
        ));
    }
    let raw = f.read(&ctx.cancel)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    if a.base_digest
        .as_ref()
        .is_some_and(|base| !base.eq_ignore_ascii_case(&digest))
    {
        return Err(ToolError::Failed("base digest mismatch".into()));
    }
    let src = std::str::from_utf8(&raw)
        .ok()
        .filter(|_| !file::has_nul(&raw))
        .ok_or_else(|| file::binary(raw.len() as u64))?;
    let n = a.edits.len();
    let out = replace(src, a.edits, &ctx.cancel)?;
    if out == src {
        return Err(ToolError::Failed("edit produced no changes".into()));
    }
    let label = a.path;
    let mut diff = Diff::default();
    let rendered = TextDiff::configure()
        .timeout(Duration::from_millis(250))
        .diff_lines(src, &out)
        .unified_diff()
        .header(&label, &label)
        .to_writer(&mut diff);
    if diff.truncated {
        const NOTE: &[u8] = b"\n[diff truncated at 256 KiB]\n";
        let n = (DIFF_CAP - NOTE.len()).min(diff.bytes.len());
        let n =
            std::str::from_utf8(&diff.bytes[..n]).map_or_else(|err| err.valid_up_to(), str::len);
        diff.bytes.truncate(n);
        diff.bytes.extend_from_slice(NOTE);
    } else {
        rendered?;
    }
    f.publish(out.as_bytes(), Some(&digest), &ctx.cancel)?;
    Ok(ToolOutput {
        raw: Some(diff.bytes),
        raw_truncated: diff.truncated,
        ..text(format!("Replaced {n} block(s)."))
    })
}

const DIFF_CAP: usize = 256 * 1024;

#[derive(Default)]
struct Diff {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Write for Diff {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(DIFF_CAP - self.bytes.len());
        self.bytes.extend_from_slice(&buf[..n]);
        if n < buf.len() {
            self.truncated = true;
            return Err(io::Error::other("diff byte cap reached"));
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
