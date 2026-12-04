use std::ops::Range;

use ion_runtime::{CancellationToken, ToolError};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Edit {
    old_text: String,
    new_text: String,
}

pub(super) fn replace(
    src: &str,
    edits: Vec<Edit>,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let body = src.strip_prefix('\u{feff}').unwrap_or(src);
    let mut doc = None;
    let crlf = body.contains("\r\n");
    let mut replacements = Vec::with_capacity(edits.len());
    for (i, e) in edits.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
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
    Ok(out)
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
