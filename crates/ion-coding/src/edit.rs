mod matching;

use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};

use self::matching::{Edit, replace};
use super::{
    args,
    file::{Target, mutate},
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
struct Args {
    path: String,
    edits: Vec<Edit>,
    base_digest: Option<String>,
}

impl Tool for EditTool {
    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:edit:v1", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        let mut spec = spec(
            "edit",
            "Replace unique, non-overlapping text blocks in the original file in one atomic edit.",
            json!({
                "path": {"type": "string"},
                "old_text": {"type": "string", "minLength": 1, "description": "Single-edit shorthand. Prefer edits."},
                "new_text": {"type": "string"},
                "base_digest": {"type": ["string", "null"]},
                "edits": {
                    "type": "array", "minItems": 1, "items": {
                        "type": "object",
                        "properties": {"old_text": {"type": "string", "minLength": 1}, "new_text": {"type": "string"}},
                        "required": ["old_text", "new_text"],
                        "additionalProperties": false
                    }
                }
            }),
            &["path"],
        );
        spec.schema["oneOf"] = json!([
            {"required": ["edits"], "not": {"anyOf": [{"required": ["old_text"]}, {"required": ["new_text"]}]}},
            {"required": ["old_text", "new_text"], "not": {"required": ["edits"]}}
        ]);
        spec
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a = parse(val)?;
            let path = paths::resolve(&self.root, &ctx.cwd, &a.path);
            mutate(path, false, ctx.cancel.clone(), move |f| edit(f, a, ctx)).await
        })
    }
}

fn parse(val: Value) -> Result<Args, ToolError> {
    if val.get("edits").is_some() {
        if val.get("old_text").is_some() || val.get("new_text").is_some() {
            return Err(ToolError::InvalidArgs(
                "use edits or old_text and new_text".into(),
            ));
        }
        return args(val);
    }
    #[derive(Deserialize)]
    struct Single {
        path: String,
        base_digest: Option<String>,
        old_text: String,
        new_text: String,
    }
    let a: Single = args(val)?;
    Ok(Args {
        path: a.path,
        base_digest: a.base_digest,
        edits: vec![Edit {
            old_text: a.old_text,
            new_text: a.new_text,
        }],
    })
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
    let src = std::str::from_utf8(&raw).map_err(|err| ToolError::Failed(err.to_string()))?;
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
    f.publish(out.as_bytes(), false, Some(&digest), &ctx.cancel)?;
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
