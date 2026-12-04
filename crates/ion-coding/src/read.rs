mod cache;

use std::{path::PathBuf, sync::Arc};

use cache::{Cache, FileStamp};

use ion_core::ReplayPolicy;
use ion_wire::ToolSpec;
use memchr::{memchr_iter, memrchr};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, spawn_blocking};

use super::{CAP, args, file, path, spec, text};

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
struct Args {
    path: PathBuf,
    offset: Option<usize>,
    byte_offset: Option<usize>,
    limit: Option<usize>,
}

impl Tool for ReadTool {
    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:read:v1", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "read",
            "Read bounded UTF-8 text by line and get the whole-file SHA-256.",
            json!({
                "path": {"type": "string"},
                "offset": {"type": ["integer", "null"], "minimum": 1},
                "byte_offset": {"type": ["integer", "null"], "minimum": 0, "description": "Absolute UTF-8 byte offset from next_byte_offset. Takes precedence over offset."},
                "limit": {"type": ["integer", "null"], "minimum": 1}
            }),
            &["path"],
        )
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Idempotent
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let path = path(&self.root, &ctx, &a.path);
            let cache = self.cache.clone();
            spawn_blocking(move || read(path, a, ctx, &cache)).await
        })
    }
}

fn read(path: PathBuf, a: Args, ctx: ToolContext, cache: &Cache) -> Result<ToolOutput, ToolError> {
    let start = a.offset.unwrap_or(1);
    let limit = a.limit.unwrap_or(2000);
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
    let mut at = 0;
    let mut line = 1;
    let mut last = None;
    let mut f = file::open_regular(&path)?;
    let opened = f.metadata()?;
    let stamp = FileStamp::new(&path, &opened)?;
    let paged = a.offset.is_some() || a.byte_offset.is_some() || a.limit.is_some();
    let cached = paged.then(|| cache.get(stamp)).flatten();
    let mut hash = Sha256::new();
    file::chunks_until(&mut f, file::SCAN_LIMIT, &ctx.cancel, |chunk| {
        if cached.is_none() {
            hash.update(chunk);
        }
        last = chunk.last().copied();
        let mut from = 0;
        for to in memchr_iter(b'\n', chunk)
            .map(|i| i + 1)
            .chain(std::iter::once(chunk.len()))
        {
            if to == from {
                continue;
            }
            if let Some(pos) = a.byte_offset {
                if at + from <= pos && pos < at + to {
                    page.start = line;
                    page.end = line.saturating_add(limit);
                }
                if at + to <= pos {
                    line += usize::from(chunk[to - 1] == b'\n');
                    from = to;
                    continue;
                }
            }
            if line >= page.start && line < page.end {
                let i = from.max(a.byte_offset.unwrap_or(0).saturating_sub(at));
                page.pos.get_or_insert(at + i);
                let n = to.min(i + cap.saturating_sub(page.bytes.len()));
                page.bytes.extend_from_slice(&chunk[i..n]);
                page.more |= n < to;
            }
            line += usize::from(chunk[to - 1] == b'\n');
            from = to;
        }
        at += chunk.len();
        let page_done = a.byte_offset.is_none_or(|pos| pos < at) && (page.more || line >= page.end);
        cached.is_none() || !page_done || at as u64 >= opened.len()
    })?;
    if !file::same_file(&opened, &f.metadata()?)?
        || !file::same_file(&opened, &std::fs::symlink_metadata(&path)?)?
    {
        return Err(ToolError::Failed("file changed during read".into()));
    }
    let total = line - usize::from(at as u64 == opened.len() && last == Some(b'\n'));
    if a.byte_offset.is_some_and(|pos| pos >= at && pos != 0) {
        return Err(ToolError::InvalidArgs(
            "byte_offset is at or beyond EOF".into(),
        ));
    }
    if page.start > total {
        return Err(ToolError::Failed(format!(
            "offset {} is beyond line {total}",
            page.start
        )));
    }
    let digest = match cached {
        None => {
            let digest = hash.finalize().into();
            cache.insert(stamp, digest);
            digest
        }
        Some(digest) => digest,
    };
    page.render(
        cap,
        total,
        &format!("sha256={:x}", sha2::digest::Output::<Sha256>::from(digest)),
    )
}

struct Page {
    bytes: Vec<u8>,
    start: usize,
    pos: Option<usize>,
    end: usize,
    more: bool,
}

impl Page {
    fn render(self, cap: usize, total: usize, digest: &str) -> Result<ToolOutput, ToolError> {
        let src = match std::str::from_utf8(&self.bytes) {
            Ok(s) => s,
            Err(err) if self.more && err.error_len().is_none() => {
                std::str::from_utf8(&self.bytes[..err.valid_up_to()])
                    .map_err(|e| ToolError::Failed(e.to_string()))?
            }
            Err(err) => return Err(ToolError::Failed(err.to_string())),
        };
        let digest_bytes = digest.len() + 1;
        let has_next = total >= self.end;
        if !self.more && !has_next && src.len() <= cap {
            if digest_bytes + src.len() <= cap {
                return Ok(text(format!("{digest}\n{src}")));
            }
            if digest_bytes >= cap {
                return Ok(text(src.into()));
            }
        }
        let last = self.start + memchr_iter(b'\n', src.as_bytes()).count();
        let next_line = "next_line=".len() + last.ilog10() as usize + 1;
        let pos = self.pos.unwrap_or(0);
        let next_byte =
            " next_byte_offset=".len() + (pos.saturating_add(cap)).max(1).ilog10() as usize + 1;
        let cursor = next_line + next_byte + 1;
        let digest = if cap >= digest_bytes + cursor + 5 {
            digest
        } else {
            ""
        };
        let prefix = if digest.is_empty() { 0 } else { digest_bytes };
        let body = cap.saturating_sub(prefix);
        let max = body.saturating_sub(next_line + 1);
        if !self.more && src.len() <= max && (!has_next || body > next_line) {
            let header = if has_next {
                format!("{digest} next_line={}", self.end)
                    .trim_start()
                    .to_owned()
            } else {
                digest.into()
            };
            return Ok(text(if header.is_empty() {
                src.into()
            } else {
                format!("{header}\n{src}")
            }));
        }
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
        let header = if digest.is_empty() {
            cursor
        } else {
            format!("{digest} {cursor}")
        };
        Ok(text(format!("{header}\n{}", &src[..n])))
    }
}
