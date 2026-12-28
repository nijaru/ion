mod cache;
pub(crate) mod image;
mod utf8;

use std::{path::PathBuf, sync::Arc};

use cache::{Cache, FileStamp, Stats};

use ion_ai::ToolSpec;
use ion_session::ReplayPolicy;
use memchr::{memchr_iter, memrchr};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use ion_agent::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, spawn_blocking};

use super::{CAP, args, file, paths, spec, text};

const MAX_LINES: usize = 2000;

#[derive(Debug, Clone, Default)]
pub struct ReadTool {
    root: PathBuf,
    cache: Arc<Cache>,
}

impl ReadTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            root: cwd,
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    offset: Option<usize>,
    byte_offset: Option<usize>,
    limit: Option<usize>,
}

impl Tool for ReadTool {
    fn facts(&self, args: &Value) -> ion_session::ToolFacts {
        crate::facts::read(args)
    }

    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:read:v2", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "read",
            "Read UTF-8 text (up to 2000 lines or 50 KiB) with SHA-256, or attach a supported image. Continue at next_line or, for a partial line, next_byte_offset.",
            json!({
                "path": {"type": "string"},
                "offset": {"type": ["integer", "null"], "minimum": 1, "description": "First line to read (1-indexed)."},
                "byte_offset": {"type": ["integer", "null"], "minimum": 0, "description": "Absolute UTF-8 byte offset from next_byte_offset. Takes precedence over offset (0 is treated as unset when offset is also set)."},
                "limit": {"type": ["integer", "null"], "minimum": 1, "description": "Maximum number of lines to read."}
            }),
            &["path"],
        )
    }

    fn parallel_group(&self) -> Option<&'static str> {
        Some(crate::FILE_READS)
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Idempotent
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "file_path", "path");
        crate::rename_arg(args, "start_line", "offset");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let root = self.root.clone();
            let cache = self.cache.clone();
            spawn_blocking(move || {
                let literal = paths::resolve(&root, &ctx.cwd, &a.path)?;
                let Some(path) = paths::fallback(&root, &ctx.cwd, &a.path, &literal) else {
                    return read(literal, a, ctx, &cache);
                };
                let note = format!("Matched path: {}\n", json!(path.to_string_lossy()));
                let mut ctx = ctx;
                ctx.byte_budget = ctx
                    .byte_budget
                    .min(CAP)
                    .checked_sub(note.len())
                    .ok_or_else(|| ToolError::Failed("matched path exceeds read budget".into()))?;
                let mut out = read(path, a, ctx, &cache)?;
                out.model_view.insert_str(0, &note);
                Ok(out)
            })
            .await
        })
    }
}

fn read(
    path: PathBuf,
    mut a: Args,
    ctx: ToolContext,
    cache: &Cache,
) -> Result<ToolOutput, ToolError> {
    // Models often fill default 0 for byte_offset alongside a line offset; treat that as unset.
    if a.offset.is_some() && a.byte_offset == Some(0) {
        a.byte_offset = None;
    }
    let start = a.offset.unwrap_or(1);
    let limit = a.limit.unwrap_or(MAX_LINES).min(MAX_LINES);
    if start == 0 || limit == 0 {
        return Err(ToolError::InvalidArgs(
            "offset and limit must be positive".into(),
        ));
    }
    let cap = ctx.byte_budget.min(CAP);
    let mut page = Page {
        bytes: Vec::new(),
        start,
        pos: a.byte_offset,
        end: start.saturating_add(limit),
        more: false,
    };
    let mut last = None;
    let mut f = file::open_regular(&path).map_err(|err| match err {
        ToolError::Failed(msg) => ToolError::Failed(format!("{msg}: {}", json!(a.path))),
        err => err,
    })?;
    let opened = f.metadata()?;
    let stamp = FileStamp::new(&path, &opened)?;
    if let Some(out) = image::read(&mut f, opened.len(), &a.path, &ctx.cancel)? {
        unchanged(&f, &opened, &path)?;
        return Ok(out);
    }
    let mut hash = Sha256::new();
    let paged = a.offset.is_some() || a.byte_offset.is_some() || a.limit.is_some();
    let cached = paged.then(|| cache.get(stamp)).flatten();
    let mut utf8 = utf8::Utf8::default();
    let (mut at, mut line) = cached
        .as_ref()
        .map_or((0, 1), |stats| stats.checkpoint(start, a.byte_offset));
    let mut blocks = Vec::new();
    let mut done = false;
    let eof = file::chunks_until(&mut f, at as u64, file::SCAN_LIMIT, &ctx.cancel, |chunk| {
        if cached.is_none() {
            if file::has_nul(chunk) || !utf8.push(chunk) {
                return false;
            }
            hash.update(chunk);
            if at >= blocks.last().map_or(0, |&(pos, _)| pos) + 64 * 1024 {
                blocks.push((at, line));
            }
        }
        if !done {
            done = page.push(chunk, at, line, limit, cap);
        }
        line += memchr_iter(b'\n', chunk).count();
        at += chunk.len();
        last = chunk.last().copied();
        cached.is_none() || !done
    })?;
    unchanged(&f, &opened, &path)?;
    // Only verified, cached reads can stop as soon as a page fills.
    if cached.is_none() && (!eof || !utf8.complete()) {
        return Err(file::binary(opened.len()));
    }
    let stats = cached.unwrap_or_else(|| {
        let stats = Stats {
            digest: hash.finalize().into(),
            blocks: blocks.into(),
            lines: if at == 0 {
                0
            } else {
                line - usize::from(last == Some(b'\n'))
            },
        };
        cache.insert(stamp, stats.clone());
        stats
    });
    let total = stats.lines;
    if a.byte_offset.is_some_and(|pos| pos >= at && pos != 0) {
        return Err(ToolError::InvalidArgs(
            "byte_offset is at or beyond EOF".into(),
        ));
    }
    if page.start > total.max(1) {
        return Err(ToolError::Failed(format!(
            "offset {} is beyond line {total}",
            page.start
        )));
    }
    page.render(
        cap,
        total,
        &format!(
            "sha256={:x}",
            sha2::digest::Output::<Sha256>::from(stats.digest)
        ),
    )
}

fn unchanged(
    f: &std::fs::File,
    opened: &std::fs::Metadata,
    path: &std::path::Path,
) -> Result<(), ToolError> {
    if !file::same_file(opened, &f.metadata()?)? || !file::same_file(opened, &path.metadata()?)? {
        return Err(ToolError::Failed("file changed during read".into()));
    }
    Ok(())
}

struct Page {
    bytes: Vec<u8>,
    start: usize,
    pos: Option<usize>,
    end: usize,
    more: bool,
}

impl Page {
    fn push(&mut self, chunk: &[u8], at: usize, line: usize, limit: usize, cap: usize) -> bool {
        let from = if let Some(pos) = self.pos {
            let i = pos.saturating_sub(at);
            if i >= chunk.len() {
                return false;
            }
            if pos >= at {
                self.start = line + memchr_iter(b'\n', &chunk[..i]).count();
                self.end = self.start.saturating_add(limit);
            }
            i
        } else if self.start > line {
            let Some(i) = memchr_iter(b'\n', chunk).nth(self.start - line - 1) else {
                return false;
            };
            i + 1
        } else {
            0
        };
        self.pos.get_or_insert(at + from);
        let end = memchr_iter(b'\n', chunk).nth(self.end - line - 1);
        let to = end.map_or(chunk.len(), |i| i + 1);
        let n = to.min(from + cap.saturating_sub(self.bytes.len()));
        self.bytes.extend_from_slice(&chunk[from..n]);
        self.more = n < to;
        self.more || end.is_some()
    }

    fn render(self, cap: usize, total: usize, digest: &str) -> Result<ToolOutput, ToolError> {
        let src = match std::str::from_utf8(&self.bytes) {
            Ok(s) => s,
            Err(err) if self.more && err.error_len().is_none() => {
                std::str::from_utf8(&self.bytes[..err.valid_up_to()])
                    .map_err(|e| ToolError::Failed(e.to_string()))?
            }
            Err(err) => return Err(ToolError::Failed(err.to_string())),
        };
        let partial = |model_view| ToolOutput {
            truncated: true,
            ..text(model_view)
        };
        let has_next = total >= self.end;
        let prefix = |n: usize| {
            let rows = memchr_iter(b'\n', &src.as_bytes()[..n]).count();
            let end = if n > 0 && src.as_bytes()[n - 1] == b'\n' {
                self.start + rows - 1
            } else {
                self.start + rows
            };
            format!("{digest} lines {}-{end} of {total}", self.start)
        };
        let range = prefix(src.len());
        let range_bytes = range.len() + 1;
        let digest_bytes = digest.len() + 1;
        let last = self.start + memchr_iter(b'\n', src.as_bytes()).count();
        let next_line = "next_line=".len() + last.ilog10() as usize + 1;
        let pos = self.pos.unwrap_or(0);
        let next_byte =
            " next_byte_offset=".len() + (pos.saturating_add(cap)).max(1).ilog10() as usize + 1;
        let cursor = next_line + next_byte + 1;
        // A complete page needs at most a line cursor. Don't split it just
        // to include a range label or reserve a byte cursor it won't use.
        let keep_digest = cap >= digest_bytes + cursor + 5;
        if !self.more {
            let room = cap - src.len();
            if has_next {
                let next = format!("next_line={}", self.end);
                let needed = next.len() + 1;
                if room >= range_bytes + needed {
                    return Ok(partial(format!("{range} {next}\n{src}")));
                }
                if room >= digest_bytes + needed {
                    return Ok(partial(format!("{digest} {next}\n{src}")));
                }
                if !keep_digest && room >= needed {
                    return Ok(partial(format!("{next}\n{src}")));
                }
            } else if room >= digest_bytes {
                return Ok(text(format!("{digest}\n{src}")));
            } else if !keep_digest {
                return Ok(text(src.into()));
            }
        }
        let digest = if keep_digest { digest } else { "" };
        let show_range = cap >= range_bytes + cursor + 5;
        let prefix_bytes = if show_range {
            range_bytes
        } else if digest.is_empty() {
            0
        } else {
            digest_bytes
        };
        let body = cap.saturating_sub(prefix_bytes);
        let max = body.saturating_sub(next_line + 1);
        let n = src.floor_char_boundary(max);
        let (n, cursor) = if let Some(i) = memrchr(b'\n', &src.as_bytes()[..n]) {
            let n = i + 1;
            let next = self.start + memchr_iter(b'\n', &src.as_bytes()[..n]).count();
            (n, format!("next_line={next}"))
        } else {
            let n = src.floor_char_boundary(body.saturating_sub(cursor));
            if n != 0 {
                (
                    n,
                    format!("next_line={} next_byte_offset={}", self.start, pos + n),
                )
            } else {
                let n = src.floor_char_boundary(body.saturating_sub(next_byte));
                if n == 0 {
                    return Err(ToolError::Failed(
                        "read budget cannot fit a UTF-8 prefix and cursor".into(),
                    ));
                }
                (n, format!("next_byte_offset={}", pos + n))
            }
        };
        let header = if show_range {
            format!("{} {cursor}", prefix(n))
        } else if digest.is_empty() {
            cursor
        } else {
            format!("{digest} {cursor}")
        };
        Ok(partial(format!("{header}\n{}", &src[..n])))
    }
}
