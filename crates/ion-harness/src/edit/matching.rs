#[path = "matching/fuzzy.rs"]
mod fuzzy;

use std::{borrow::Cow, ops::Range, time::Duration};

use ion_agent::{CancellationToken, ToolError};
use serde::Deserialize;
use similar::{Algorithm, DiffTag};
use unicode_normalization::UnicodeNormalization;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    pub(super) old_text: String,
    pub(super) new_text: String,
}

pub(super) fn replace(
    src: &str,
    edits: Vec<Edit>,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let body = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bom = src.len() != body.len();
    let mut doc = Document::new(body);
    let mut replacements = Vec::with_capacity(edits.len());
    for (i, e) in edits.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let old = lf(without_bom(&e.old_text, bom));
        let idx = i + 1;
        if old.is_empty() {
            return Err(ToolError::InvalidArgs(format!(
                "edit {idx} has empty old_text"
            )));
        }
        let (at, fuzzy) = match doc.find(&old) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return Err(ToolError::Failed(format!(
                    "edit {idx} was not found; re-read the file and copy the current text, including indentation and surrounding lines"
                )));
            }
            Err(n) => {
                let qualifier = if n == COUNT_LIMIT { "at least " } else { "" };
                return Err(ToolError::Failed(format!(
                    "edit {idx} matched {qualifier}{n} occurrences; provide more context"
                )));
            }
        };
        let eol = local_ending(body, at.start);
        let matched = &body[at.clone()];
        let new = lf(without_bom(&e.new_text, bom));
        let new = if old == new {
            matched.to_owned()
        } else if fuzzy || matched.split(eol).any(|s| s.contains(['\r', '\n'])) {
            preserve(matched, &old, &new, eol)
        } else if eol == "\n" {
            new.into_owned()
        } else {
            new.replace('\n', eol)
        };
        replacements.push((at, new, idx));
    }
    replacements.sort_by_key(|(at, _, _)| at.start);
    let mut out = String::with_capacity(src.len());
    out.push_str(&src[..src.len() - body.len()]);
    let mut pos = 0;
    let mut prev = 0;
    for (at, new, idx) in replacements {
        if at.start < pos {
            return Err(ToolError::Failed(format!(
                "edits {} and {} overlap",
                prev.min(idx),
                prev.max(idx)
            )));
        }
        append(&mut out, &body[pos..at.start]);
        append(&mut out, &new);
        pos = at.end;
        prev = idx;
    }
    append(&mut out, &body[pos..]);
    Ok(out)
}

fn append(out: &mut String, part: &str) {
    // Two separate breaks at a replacement boundary must not become one CRLF.
    if out.ends_with('\r') && part.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(part);
}

fn local_ending(src: &str, at: usize) -> &str {
    // The last unterminated line inherits the preceding line's break.
    ending(&src[at..]).unwrap_or_else(|| {
        let before = &src[..at];
        match before.rfind(['\r', '\n']) {
            Some(i) if before[..=i].ends_with("\r\n") => "\r\n",
            Some(i) => &before[i..=i],
            None => "\n",
        }
    })
}

fn without_bom(s: &str, bom: bool) -> &str {
    if bom {
        s.strip_prefix('\u{feff}').unwrap_or(s)
    } else {
        s
    }
}

fn lf(s: &str) -> Cow<'_, str> {
    if s.contains('\r') {
        Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(s)
    }
}

fn ending(s: &str) -> Option<&str> {
    let i = s.find(['\r', '\n'])?;
    Some(if s[i..].starts_with("\r\n") {
        "\r\n"
    } else {
        &s[i..i + 1]
    })
}

// Rechecking every overlapping match can cost a full needle comparison per
// byte. Once ambiguity is clear, bound the work spent on the diagnostic.
const COUNT_LIMIT: usize = 100;

enum Boundary {
    Anywhere,
    WholeLines,
    LineEnd,
}

fn unique(
    src: &str,
    old: &str,
    boundary: Boundary,
    mut project: impl FnMut(Range<usize>) -> Option<Range<usize>>,
) -> Result<Option<Range<usize>>, usize> {
    if old.is_empty() {
        return Ok(None);
    }
    let finder = memchr::memmem::Finder::new(old);
    let src = src.as_bytes();
    let mut from = 0;
    let mut span = None;
    let mut count = 0;
    while let Some(i) = finder.find(&src[from..]).map(|i| i + from) {
        let end = i + old.len();
        // Advance to the next possible boundary, not past the match: two
        // overlapping multiline matches still make the edit ambiguous.
        from = i + 1;
        match boundary {
            Boundary::WholeLines => {
                from = memchr::memchr(b'\n', &src[i..]).map_or(src.len(), |n| i + n + 1);
                if (i > 0 && src[i - 1] != b'\n')
                    || (!old.ends_with('\n') && !matches!(src.get(end), None | Some(b'\n')))
                {
                    continue;
                }
            }
            Boundary::LineEnd if !matches!(src.get(end), None | Some(b'\n')) => {
                // The last line may end at EOF rather than a newline.
                from = memchr::memchr(b'\n', &src[end..]).map_or(src.len() - old.len(), |n| i + n);
                continue;
            }
            _ => {}
        }
        if let Some(at) = project(i..end) {
            count += 1;
            if count == COUNT_LIMIT {
                return Err(count);
            }
            span = Some(at);
        }
    }
    if count > 1 { Err(count) } else { Ok(span) }
}

type Match = Option<(Range<usize>, bool)>;

struct Document<'a> {
    lines: Cow<'a, str>,
    removed: Vec<usize>,
    trimmed: Option<Lines>,
    fuzzy: Option<Lines>,
}

impl<'a> Document<'a> {
    fn new(src: &'a str) -> Self {
        let lines = lf(src);
        let removed = src
            .match_indices("\r\n")
            .enumerate()
            .map(|(n, (i, _))| i - n)
            .collect();
        Self {
            lines,
            removed,
            trimmed: None,
            fuzzy: None,
        }
    }

    fn original(&self, n: usize) -> usize {
        n + self.removed.partition_point(|&i| i < n)
    }

    fn find(&mut self, old: &str) -> Result<Match, usize> {
        let (span, fuzzy) = if let Some(span) = unique(&self.lines, old, Boundary::Anywhere, Some)?
        {
            (span, false)
        } else if let Some(span) = self
            .trimmed
            .get_or_insert_with(|| Lines::new(&self.lines, trim))
            .find(old, trim)?
        {
            (span, true)
        } else if let Some(span) = self
            .fuzzy
            .get_or_insert_with(|| Lines::new(&self.lines, normalize))
            .find_fuzzy(&self.lines, old)?
        {
            (span, true)
        } else {
            return Ok(None);
        };
        Ok(Some((
            self.original(span.start)..self.original(span.end),
            fuzzy,
        )))
    }
}

struct Lines {
    text: String,
    spans: Vec<(usize, usize, usize)>,
}

impl Lines {
    fn new(src: &str, normalize: fn(&str) -> Cow<'_, str>) -> Self {
        let mut text = String::with_capacity(src.len());
        let mut spans = Vec::new();
        let mut pos = 0;
        for line in src.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            spans.push((pos, pos + body.len(), text.len()));
            text.push_str(&normalize(body));
            if line.ends_with('\n') {
                text.push('\n');
            }
            pos += line.len();
        }
        Self { text, spans }
    }

    fn find(
        &self,
        old: &str,
        normalize: fn(&str) -> Cow<'_, str>,
    ) -> Result<Option<Range<usize>>, usize> {
        let Some(needle) = normalized_lines(old, normalize) else {
            return Ok(None);
        };
        let Some(at) = unique(&self.text, &needle, Boundary::WholeLines, Some)? else {
            return Ok(None);
        };
        let line = memchr::memchr_iter(b'\n', &self.text.as_bytes()[..at.start]).count();
        let n = memchr::memchr_iter(b'\n', needle.as_bytes()).count();
        let end = if needle.ends_with('\n') {
            self.spans[line + n - 1].1 + 1
        } else {
            self.spans[line + n].1
        };
        Ok(Some(self.spans[line].0..end))
    }

    fn find_fuzzy(&self, src: &str, old: &str) -> Result<Option<Range<usize>>, usize> {
        let Some(needle) = normalized_lines(old, normalize) else {
            return Ok(None);
        };
        // A trailing space in a fragment can separate tokens. Only discard it
        // at a line boundary, never to match a prefix of a longer identifier.
        let needs_eol = !old.ends_with('\n') && old.ends_with(char::is_whitespace);
        let mut start_map = None;
        let mut end_map = None;
        let boundary = if needs_eol {
            Boundary::LineEnd
        } else {
            Boundary::Anywhere
        };
        unique(&self.text, &needle, boundary, |at| {
            let a = self.original(src, at.start, false, &mut start_map)?;
            let b = self.original(src, at.end, true, &mut end_map)?;
            (a < b).then_some(a..b)
        })
    }

    fn original(
        &self,
        src: &str,
        at: usize,
        end: bool,
        cached: &mut Option<(usize, fuzzy::Map)>,
    ) -> Option<usize> {
        let line = self
            .spans
            .partition_point(|&(_, _, pos)| pos <= at)
            .checked_sub(1)?;
        let (a, b, norm) = self.spans[line];
        // A match starting at a newline skips trimmed whitespace. Its end
        // never owns whitespace on either side of a line break.
        if !end && self.text.as_bytes().get(at) == Some(&b'\n') {
            return Some(b);
        }
        if at == norm {
            return Some(a);
        }
        if at == self.text.len() && src.ends_with('\n') {
            return Some(src.len());
        }
        if cached.as_ref().is_none_or(|(i, _)| *i != line) {
            *cached = Some((line, fuzzy::Map::new(&src[a..b])));
        }
        cached
            .as_ref()
            .and_then(|(_, map)| map.at(at - norm))
            .map(|i| a + i)
    }
}

fn normalized_lines(src: &str, normalize: fn(&str) -> Cow<'_, str>) -> Option<String> {
    let mut out = String::with_capacity(src.len());
    for line in src.split_inclusive('\n') {
        out.push_str(&normalize(line.strip_suffix('\n').unwrap_or(line)));
        if line.ends_with('\n') {
            out.push('\n');
        }
    }
    // Don't match fewer lines than the replacement's unchanged context uses.
    if out.is_empty() || (out.ends_with('\n') && !src.ends_with('\n')) {
        return None;
    }
    Some(out)
}

fn trim(s: &str) -> Cow<'_, str> {
    Cow::Borrowed(s.trim_end_matches([' ', '\t']))
}

fn normalize(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        return Cow::Borrowed(s.trim_end());
    }
    let text: String = s.nfkc().map(fuzzy::fold).collect();
    Cow::Owned(text.trim_end().to_owned())
}

fn preserve(src: &str, old: &str, new: &str, eol: &str) -> String {
    let src = src.split_inclusive(['\r', '\n']);
    let mut lines = Vec::new();
    let mut src = src.peekable();
    while let Some(line) = src.next() {
        let end = if line.ends_with('\r') && src.next_if_eq(&"\n").is_some() {
            "\r\n"
        } else {
            ending(line).unwrap_or("")
        };
        lines.push((line.trim_end_matches(['\r', '\n']), end));
    }
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let mut out = String::with_capacity(new.len());
    for op in similar::capture_diff_slices_deadline(
        Algorithm::Myers,
        &a,
        &b,
        std::time::Instant::now().checked_add(Duration::from_millis(250)),
    ) {
        if op.tag() == DiffTag::Equal {
            for i in op.old_range() {
                let (body, end) = lines[i];
                append(&mut out, body);
                append(&mut out, end);
            }
        } else {
            // Pair changed lines by position. Extra lines inherit the last
            // replaced break; pure insertions use the surrounding line style.
            let start = op.old_range().start;
            let mut style = lines
                .get(start)
                .filter(|(_, end)| !end.is_empty())
                .or_else(|| lines[..start].last())
                .map_or(eol, |&(_, end)| end);
            let mut replaced = lines[op.old_range()].iter();
            for line in &b[op.new_range()] {
                if let Some(line) = line.strip_suffix('\n') {
                    if let Some(&(_, end)) = replaced.next()
                        && !end.is_empty()
                    {
                        style = end;
                    }
                    out.push_str(line);
                    append(&mut out, style);
                } else {
                    out.push_str(line);
                }
            }
        }
    }
    out
}
