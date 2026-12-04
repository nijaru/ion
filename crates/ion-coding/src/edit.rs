use std::{
    io::{self, Write},
    ops::Range,
    path::PathBuf,
    time::Duration,
};

use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, spawn_blocking};

use super::{
    args,
    file::{Target, check_cancel},
    path, spec, text,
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
    path: PathBuf,
    edits: Vec<Edit>,
    base_digest: Option<String>,
}

#[derive(Deserialize)]
struct Edit {
    old_text: String,
    new_text: String,
}

impl Tool for EditTool {
    fn execution_identity(&self) -> String {
        format!(
            "{}:v1:{:?}",
            std::any::type_name::<Self>(),
            self.root.as_os_str().as_encoded_bytes()
        )
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "edit",
            "Replace unique, non-overlapping text blocks in the original file in one atomic edit.",
            json!({
                "path": {"type": "string"},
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
            &["path", "edits"],
        )
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let path = path(&self.root, &ctx, &a.path);
            spawn_blocking(move || edit(path, a, ctx)).await
        })
    }
}

fn edit(path: PathBuf, a: Args, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
    if a.edits.is_empty() {
        return Err(ToolError::InvalidArgs(
            "edits must contain at least one replacement".into(),
        ));
    }
    let f = Target::lock(&path, false, &ctx.cancel)?;
    let raw = f.read(&ctx.cancel)?;
    let digest = format!("{:x}", Sha256::digest(&raw));
    if a.base_digest
        .as_ref()
        .is_some_and(|base| !base.eq_ignore_ascii_case(&digest))
    {
        return Err(ToolError::Failed("base digest mismatch".into()));
    }
    let src = std::str::from_utf8(&raw).map_err(|err| ToolError::Failed(err.to_string()))?;
    let body = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut doc = None;
    let crlf = body.contains("\r\n");
    let mut replacements = Vec::with_capacity(a.edits.len());
    for (i, e) in a.edits.into_iter().enumerate() {
        check_cancel(&ctx.cancel)?;
        let old = e.old_text;
        if old.is_empty() {
            return Err(ToolError::InvalidArgs(format!(
                "edit {} has empty old_text",
                i + 1
            )));
        }
        let span = exact(body, &old)
            .and_then(|found| {
                if let Some(span) = found {
                    return Ok(span);
                }
                let doc = doc.get_or_insert_with(|| Document::new(body));
                let at = doc.find(&old.replace("\r\n", "\n"))?;
                Ok(doc.original(at.start)..doc.original(at.end))
            })
            .map_err(|msg| ToolError::Failed(format!("edit {} {msg}", i + 1)))?;
        let crlf = body[span.start..].find('\n').map_or(crlf, |i| {
            let pos = span.start + i;
            pos > 0 && body.as_bytes()[pos - 1] == b'\r'
        });
        let mut new = e.new_text.replace("\r\n", "\n");
        if crlf {
            new = new.replace('\n', "\r\n");
        }
        replacements.push((span, new));
    }
    replacements.sort_unstable_by_key(|(at, _)| at.start);
    let n = replacements.len();
    let mut out = String::with_capacity(src.len());
    out.push_str(&src[..src.len() - body.len()]);
    let mut pos = 0;
    for (at, new) in replacements {
        if at.start < pos {
            return Err(ToolError::Failed("edits overlap".into()));
        }
        out.push_str(&body[pos..at.start]);
        out.push_str(&new);
        pos = at.end;
    }
    out.push_str(&body[pos..]);
    let label = a.path.to_string_lossy();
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

fn exact(src: &str, old: &str) -> Result<Option<Range<usize>>, &'static str> {
    let finder = memchr::memmem::Finder::new(old);
    let src = src.as_bytes();
    let mut from = 0;
    let mut span = None;
    while let Some(i) = finder.find(&src[from..]).map(|i| i + from) {
        let end = i + old.len();
        if !inside_crlf(src, i) && !inside_crlf(src, end) {
            if span.is_some() {
                return Err("is ambiguous");
            }
            span = Some(i..end);
        }
        from = i + 1;
    }
    Ok(span)
}

fn inside_crlf(src: &[u8], i: usize) -> bool {
    i > 0 && src[i - 1] == b'\r' && src.get(i) == Some(&b'\n')
}

struct Document {
    lines: String,
    removed: Vec<usize>,
    trimmed: Option<Trimmed>,
}

impl Document {
    fn new(src: &str) -> Self {
        let mut lines = String::with_capacity(src.len());
        let mut removed = Vec::new();
        let mut pos = 0;
        for (i, _) in src.match_indices("\r\n") {
            lines.push_str(&src[pos..i]);
            removed.push(lines.len());
            pos = i + 1;
        }
        lines.push_str(&src[pos..]);
        Self {
            lines,
            removed,
            trimmed: None,
        }
    }

    fn original(&self, n: usize) -> usize {
        n + self.removed.partition_point(|&i| i < n)
    }

    fn find(&mut self, old: &str) -> Result<Range<usize>, &'static str> {
        if let Some(span) = exact(&self.lines, old)? {
            return Ok(span);
        }
        self.trimmed
            .get_or_insert_with(|| Trimmed::new(&self.lines))
            .find(old)
    }
}

struct Trimmed {
    text: String,
    spans: Vec<(usize, usize)>,
}

impl Trimmed {
    fn new(src: &str) -> Self {
        let mut text = String::with_capacity(src.len());
        let mut spans = Vec::new();
        let mut pos = 0;
        for line in src.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            spans.push((pos, pos + body.len()));
            text.push_str(trim(body));
            if line.ends_with('\n') {
                text.push('\n');
            }
            pos += line.len();
        }
        Self { text, spans }
    }

    fn find(&self, old: &str) -> Result<Range<usize>, &'static str> {
        let mut needle = String::with_capacity(old.len());
        for line in old.split_inclusive('\n') {
            needle.push_str(trim(line.strip_suffix('\n').unwrap_or(line)));
            if line.ends_with('\n') {
                needle.push('\n');
            }
        }
        if needle.is_empty() {
            return Err("was not found");
        }
        let trailing = needle.ends_with('\n');
        let mut out = None;
        let finder = memchr::memmem::Finder::new(&needle);
        let src = self.text.as_bytes();
        let mut from = 0;
        while let Some(i) = finder.find(&src[from..]).map(|i| i + from) {
            let end = i + needle.len();
            from = i + 1;
            if (i == 0 || src[i - 1] == b'\n')
                && (trailing || end == src.len() || src[end] == b'\n')
            {
                if out.is_some() {
                    return Err("is ambiguous");
                }
                out = Some(i);
            }
        }
        let i = out.ok_or("was not found")?;
        let line = memchr::memchr_iter(b'\n', &src[..i]).count();
        let n = memchr::memchr_iter(b'\n', needle.as_bytes()).count();
        let end = if trailing {
            self.spans[line + n - 1].1 + 1
        } else {
            self.spans[line + n].1
        };
        Ok(self.spans[line].0..end)
    }
}

fn trim(s: &str) -> &str {
    s.trim_end_matches([' ', '\t'])
}
