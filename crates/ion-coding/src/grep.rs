use std::{collections::VecDeque, path::PathBuf};

use ion_core::ReplayPolicy;
use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, spawn_blocking};
use ion_wire::ToolSpec;
use regex::RegexBuilder;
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

#[derive(Deserialize)]
struct Args {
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
    fn execution_identity(&self) -> String {
        crate::root_identity("ion-coding:grep:v3", &self.root)
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "grep",
            "Search text files and show matching lines with paths and line numbers.",
            json!({
                "pattern": {"type": "string"},
                "path": {"type": "string"},
                "glob": {"type": "string", "description": "File glob relative to the search path. Prefix with ! to exclude matches."},
                "literal": {"type": "boolean"},
                "ignore_case": {"type": "boolean"},
                "context": {"type": "integer", "minimum": 0, "maximum": 2000},
                "limit": {"type": "integer", "minimum": 1}
            }),
            &["pattern"],
        )
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Idempotent
    }

    fn prepare_args(&self, args: &mut Value) {
        crate::rename_arg(args, "ignoreCase", "ignore_case");
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let a: Args = args(val)?;
            let root = self.root.clone();
            spawn_blocking(move || run(root, a, ctx)).await
        })
    }
}

fn run(root: PathBuf, a: Args, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
    let path = paths::resolve_read(&root, &ctx.cwd, a.path.as_deref().unwrap_or("."))?;
    let pattern = if a.literal {
        regex::escape(&a.pattern)
    } else {
        a.pattern
    };
    let invalid = |err: regex::Error| ToolError::InvalidArgs(err.to_string());
    let re = RegexBuilder::new(&pattern)
        .case_insensitive(a.ignore_case)
        .size_limit(2 * 1024 * 1024)
        .build()
        .map_err(invalid)?;
    let glob = a
        .glob
        .as_deref()
        .map(|pattern| {
            let exclude = pattern.starts_with('!');
            let pattern = pattern.strip_prefix('!').unwrap_or(pattern);
            Glob::relative(pattern.trim_start_matches("./")).map(|glob| (glob, exclude))
        })
        .transpose()
        .map_err(invalid)?;
    let mut out = Output::new(ctx.byte_budget, None, usize::MAX)?;
    let mut matches = 0;
    let mut skipped = 0;
    let limit = a.limit.unwrap_or(100);
    let context = a.context.unwrap_or(0);
    if limit == 0 || context > 2000 {
        return Err(ToolError::InvalidArgs(
            "limit must be positive and context at most 2000".into(),
        ));
    }
    let missed = walk(&path, &ctx.cancel, |file, rel| {
        let rel = posix(rel);
        if glob
            .as_ref()
            .is_some_and(|(glob, exclude)| glob.matches(&rel) == *exclude)
        {
            return Ok(true);
        }
        let src = match source(file, &ctx) {
            Ok(Some(src)) => src,
            Ok(None) => return Ok(true),
            Err(err) if file == path || matches!(err, ToolError::Cancelled) => return Err(err),
            Err(_) => {
                skipped += 1;
                return Ok(true);
            }
        };
        let mut before = VecDeque::new();
        let mut after: usize = 0;
        for (i, line) in src.lines().enumerate() {
            file::check_cancel(&ctx.cancel)?;
            if re.is_match(line) {
                if matches == limit {
                    out.omit();
                    return Ok(false);
                }
                matches += 1;
                for (n, line) in before.drain(..) {
                    if !row(&mut out, &rel, n, '-', line) {
                        return Ok(false);
                    }
                }
                if !row(&mut out, &rel, i + 1, ':', line) {
                    return Ok(false);
                }
                after = context;
            } else if after != 0 {
                if !row(&mut out, &rel, i + 1, '-', line) {
                    return Ok(false);
                }
                after -= 1;
            } else if context != 0 {
                if before.len() == context {
                    before.pop_front();
                }
                before.push_back((i + 1, line));
            }
        }
        Ok(true)
    })?;
    Ok(out.finish_search("(no matches)", skipped + missed))
}

fn source(path: &std::path::Path, ctx: &ToolContext) -> Result<Option<String>, ToolError> {
    let mut file = file::open_regular(path)?;
    let mut buf = Vec::new();
    let mut binary = false;
    file::chunks_until(&mut file, file::SCAN_LIMIT, &ctx.cancel, |chunk| {
        if memchr::memchr(0, chunk).is_some() {
            binary = true;
            return false;
        }
        buf.extend_from_slice(chunk);
        true
    })?;
    Ok(if binary {
        None
    } else {
        Some(
            String::from_utf8(buf)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()),
        )
    })
}

fn row(out: &mut Output, path: &str, n: usize, sep: char, line: &str) -> bool {
    let mut chars = line.char_indices();
    if let Some((i, _)) = chars.nth(499)
        && chars.next().is_some()
    {
        out.clipped_row = true;
        out.push(&format!("{path}{sep}{n}{sep}{}…", &line[..i]))
    } else {
        out.push(&format!("{path}{sep}{n}{sep}{line}"))
    }
}
