use std::{collections::VecDeque, path::PathBuf};

use bstr::ByteSlice;
use ion_agent::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};
use ion_ai::ToolSpec;
use ion_session::ReplayPolicy;
use regex::bytes::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    args, file, paths,
    search::{Glob, Output, posix, walk},
    spec,
};

#[derive(Debug, Clone, Default)]
pub struct GrepTool {
    root: PathBuf,
}

impl GrepTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self { root: cwd }
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Matches,
    Files,
    Count,
}

#[derive(Deserialize)]
struct Args {
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    offset: usize,
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    ignore_case: bool,
    context: Option<usize>,
    limit: Option<usize>,
}

impl Tool for GrepTool {
    fn facts(&self, args: &Value) -> ion_session::ToolFacts {
        crate::facts::search(args)
    }

    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:grep:v3", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "grep",
            "Search text by regex or literal. Returns path and line number with each match by default. Respects ignore rules. Set path to search inside an ignored directory.",
            json!({
                "pattern": {"type": "string"},
                "path": {"type": "string"},
                "glob": {"type": "string", "description": "File glob relative to the search path. Prefix with ! to exclude matches."},
                "literal": {"type": "boolean"},
                "ignore_case": {"type": "boolean"},
                "mode": {"type":"string","enum":["matches","files","count"],"description":"Default matches. Files and count return one result per matching file."},
                "offset": {"type":"integer","minimum":0,"description":"Skip this many results, not context lines. Continue with next_offset."},
                "context": {"type": "integer", "minimum": 0, "maximum": 2000,"description":"Surrounding lines in matches mode."},
                "limit": {"type": "integer", "minimum": 1}
            }),
            &["pattern"],
        )
    }

    fn parallel_group(&self) -> Option<&'static str> {
        Some(crate::FILE_READS)
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Idempotent
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "ignoreCase", "ignore_case");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let mut a: Args = args(val)?;
            let workspace = ctx.cwd.join(&self.root);
            paths::read_tool(&self.root, a.path.take(), ctx, move |path, ctx| {
                run(workspace, path, a, ctx)
            })
            .await
        })
    }
}

fn run(
    workspace: PathBuf,
    path: PathBuf,
    a: Args,
    ctx: ToolContext,
) -> Result<ToolOutput, ToolError> {
    let pattern = if a.literal {
        regex::escape(&a.pattern)
    } else {
        a.pattern
    };
    let re = RegexBuilder::new(&pattern)
        .case_insensitive(a.ignore_case)
        .size_limit(2 * 1024 * 1024)
        .build()
        .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
    let glob = a
        .glob
        .as_deref()
        .map(|pattern| {
            let exclude = pattern.starts_with('!');
            let pattern = pattern.strip_prefix('!').unwrap_or(pattern);
            Glob::relative(pattern.trim_start_matches("./")).map(|glob| (glob, exclude))
        })
        .transpose()
        .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
    let mut buf = Vec::new();
    let mut skipped = 0;
    let mut binary = 0;
    let limit = a.limit.unwrap_or(100);
    let context = a.context.unwrap_or(0);
    if limit == 0 || context > 2000 {
        return Err(ToolError::InvalidArgs(
            "limit must be positive and context at most 2000".into(),
        ));
    }
    let mut hits = Hits {
        re,
        mode: a.mode,
        skip: a.offset,
        left: limit,
        context,
        out: Output::new(ctx.byte_budget, None, usize::MAX)?,
    };
    let missed = walk(&workspace, &path, &ctx.cancel, |file, rel| {
        let rel = posix(rel);
        if glob
            .as_ref()
            .is_some_and(|(glob, exclude)| glob.matches(&rel) == *exclude)
        {
            return Ok(true);
        }
        match source(file, &ctx, &mut buf) {
            Ok(true) => hits.scan(&rel, &buf, &ctx),
            Ok(false) => {
                binary += 1;
                Ok(true)
            }
            Err(err) if file == path || matches!(err, ToolError::Cancelled) => Err(err),
            Err(_) => {
                skipped += 1;
                Ok(true)
            }
        }
    })?;
    Ok(hits.out.finish_grep(binary, skipped + missed, a.offset))
}

// A late NUL or a changed file invalidates earlier hits. Reuse the scan buffer
// and decode only visible snippets, never a second lossy copy of the whole file.
fn source(path: &std::path::Path, ctx: &ToolContext, buf: &mut Vec<u8>) -> Result<bool, ToolError> {
    let mut file = file::open_regular(path)?;
    buf.clear();
    file::chunks_until(&mut file, 0, file::SCAN_LIMIT, &ctx.cancel, |chunk| {
        if file::has_nul(chunk) {
            return false;
        }
        buf.extend_from_slice(chunk);
        true
    })
}

struct Hits {
    mode: Mode,
    skip: usize,
    re: Regex,
    left: usize,
    context: usize,
    out: Output,
}

impl Hits {
    fn scan(&mut self, path: &str, src: &[u8], ctx: &ToolContext) -> Result<bool, ToolError> {
        if self.mode != Mode::Matches {
            return self.summary(path, src, ctx);
        }
        let mut before = VecDeque::new();
        let mut after = 0;
        let mut omitted = false;
        for (i, line) in src.lines().enumerate() {
            file::check_cancel(&ctx.cancel)?;
            let n = i + 1;
            // Earlier hits can still provide leading context for this page.
            let hit = self.re.find(line).filter(|_| !self.skip_result());
            if let Some(m) = hit
                && self.left != 0
            {
                self.left -= 1;
                let row = self.row(path, n, ':', line, m.range());
                // Keep the match ahead of optional context when space is tight.
                let mut room = self
                    .out
                    .remaining()
                    .min(self.out.grep_room())
                    .saturating_sub(row.len());
                let mut rows = Vec::new();
                for (n, line) in before.drain(..).rev() {
                    let prev = self.row(path, n, '-', line, 0..0);
                    if prev.len() + 1 > room {
                        self.out.clipped_row = true;
                        break;
                    }
                    room -= prev.len() + 1;
                    rows.push(prev);
                }
                for prev in rows.iter().rev() {
                    self.out.push(prev);
                }
                if !self.out.result(&row) {
                    return Ok(false);
                }
                after = self.context;
            } else {
                // A later match proves truncation, but may still belong to the
                // final context window. It mustn't extend that window.
                omitted |= hit.is_some();
                if after != 0 {
                    let row = self.row(path, n, '-', line, 0..0);
                    if !self.out.push(&row) {
                        return Ok(false);
                    }
                    after -= 1;
                } else if self.left != 0 && self.context != 0 {
                    if before.len() == self.context {
                        before.pop_front();
                    }
                    before.push_back((n, line));
                }
                if omitted && after == 0 {
                    break;
                }
            }
        }
        if omitted {
            self.out.omit();
        }
        Ok(!omitted)
    }

    fn skip_result(&mut self) -> bool {
        if self.skip == 0 {
            return false;
        }
        self.skip -= 1;
        true
    }

    fn summary(&mut self, path: &str, src: &[u8], ctx: &ToolContext) -> Result<bool, ToolError> {
        let mut count = 0;
        for line in src.lines() {
            file::check_cancel(&ctx.cancel)?;
            if !self.re.is_match(line) {
                continue;
            }
            if count == 0 {
                if self.skip_result() {
                    return Ok(true);
                }
                if self.left == 0 {
                    self.out.omit();
                    return Ok(false);
                }
                self.left -= 1;
                if self.mode == Mode::Files {
                    return Ok(self.out.result(path));
                }
            }
            count += 1;
        }
        Ok(count == 0 || self.out.result(&format!("{path}:{count}")))
    }

    fn row(
        &mut self,
        path: &str,
        n: usize,
        sep: char,
        line: &[u8],
        hit: std::ops::Range<usize>,
    ) -> String {
        let mut row = format!("{path}{sep}{n}{sep}");
        let room = self.out.grep_room().saturating_sub(row.len());
        let (snippet, clipped) = preview(line, hit, room);
        self.out.clipped_row |= clipped;
        row.push_str(&snippet);
        row
    }
}

fn preview(line: &[u8], hit: std::ops::Range<usize>, room: usize) -> (String, bool) {
    let (prefix, end) = window(line, room, false);
    if hit.end <= end {
        return (prefix, end < line.len());
    }
    // A prefix alone would hide the match. Keep up to 80 bytes of leading
    // context without splitting a character or crowding the match out.
    let leading = (room.saturating_sub(hit.len() + 6) / 2).min(80);
    let start = line[..hit.start]
        .char_indices()
        .rev()
        .take_while(|(i, _, _)| hit.start - i <= leading)
        .last()
        .map_or(hit.start, |(i, _, _)| i);
    let (snippet, end) = window(&line[start..], room, start != 0);
    // The character limit can bind before the byte budget. Drop optional
    // context rather than clipping the match (e.g. a diagnostic's location).
    if start < hit.start && start + end < hit.end {
        return (window(&line[hit.start..], room, true).0, true);
    }
    (snippet, true)
}

fn window(line: &[u8], room: usize, leading: bool) -> (String, usize) {
    let mut text = if leading {
        String::from("…")
    } else {
        String::new()
    };
    let width = 500 - usize::from(leading);
    for (n, (i, end, ch)) in line.char_indices().enumerate() {
        let more = end < line.len();
        if (more && n + 1 == width) || text.len() + ch.len_utf8() + if more { 3 } else { 0 } > room
        {
            text.push('…');
            return (text, i);
        }
        text.push(ch);
    }
    (text, line.len())
}
