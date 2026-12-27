use std::{collections::VecDeque, mem::size_of, ops::Range};

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Span, Style,
    display::{glyph, printable_ascii, spans, width, wrap_cells, wrap_space},
    screen::Continuation,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Row {
    pub spans: Vec<Span>,
    pub(super) prefix: usize,
    pub(super) prose: bool,
    // Only multi-line table rows need separate reading order per column.
    pub(super) cells: Box<[CellRun]>,
    pub wrap: Wrap,
    pub continuation: Continuation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CellRun {
    pub bytes: Range<usize>,
    pub wrap: Wrap,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Wrap {
    #[default]
    Break,
    Space,
    Word,
}

impl Row {
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    pub fn plain(s: impl Into<String>, style: Style) -> Self {
        Self {
            spans: vec![Span::new(s, style)],
            ..Self::default()
        }
    }

    pub fn push(&mut self, s: &str, style: Style) {
        if s.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.style == style
        {
            last.text.push_str(s);
        } else {
            self.spans.push(Span::new(s, style));
        }
    }

    #[cfg(test)]
    pub fn content(&self) -> String {
        let text = self.text();
        text[self.prefix..].to_owned()
    }

    pub fn clipped(&self, w: u16) -> Self {
        if w == 0 {
            return Self::default();
        }
        let text = self.text();
        let end = spans(&text, w).next().map_or(0, |r| r.end);
        if end == text.len() {
            return self.clone();
        }
        let mut left = if w > 1 {
            spans(&text, w - 1).next().map_or(0, |r| r.end)
        } else {
            0
        };
        let mut row = Self::default();
        for span in &self.spans {
            let n = left.min(span.text.len());
            row.push(&span.text[..n], span.style);
            left -= n;
            if left == 0 {
                row.push("…", span.style);
                break;
            }
        }
        row
    }

    pub(super) fn push_glyphs(
        &mut self,
        line: &str,
        inner: u16,
        mut style: impl FnMut(usize) -> Style,
    ) {
        let mut col = 0;
        for (off, g) in line.grapheme_indices(true) {
            let (g, n) = glyph(g, inner, col);
            col += n;
            self.push(g, style(off));
        }
    }

    pub(super) fn join(&mut self, text: &str, last: Range<usize>, r: Range<usize>) {
        if text[last.end..r.start].contains('\n') {
            return;
        }
        let end = last.end;
        // Restore spaces lost to reflow or indistinguishable from frame padding.
        let trailing = text[last].bytes().rev().take_while(|&b| b == b' ').count();
        self.continuation.gap = Some(r.start - end + trailing);
        self.wrap = if end == r.start
            && !text[..end].ends_with(char::is_whitespace)
            && !text[r].starts_with(char::is_whitespace)
        {
            Wrap::Word
        } else {
            Wrap::Space
        };
    }

    pub fn bytes(&self) -> usize {
        size_of_val(&*self.cells)
            + self.spans.capacity() * size_of::<Span>()
            + self.spans.iter().map(|s| s.text.capacity()).sum::<usize>()
    }
}

#[derive(Default)]
pub(crate) struct Rows {
    pub rows: Vec<Row>,
    pub starts: Vec<usize>,
}

pub(super) fn row_at(starts: &[usize], source: usize, sub_row: usize) -> usize {
    let first = starts.partition_point(|&at| at < source);
    let end = starts.partition_point(|&at| at <= source);
    first.saturating_add(sub_row).min(end.saturating_sub(1))
}

impl Rows {
    pub fn push(&mut self, row: Row, at: usize) {
        self.rows.push(row);
        self.starts
            .push(at.max(self.starts.last().copied().unwrap_or(0)));
    }

    pub fn append(&mut self, rows: Self) {
        for (row, at) in rows.rows.into_iter().zip(rows.starts) {
            self.push(row, at);
        }
    }

    pub fn literal(&mut self, s: &str, style: Style, prefix: &Row, next: &Row, w: u16, at: usize) {
        self.wrap(
            &[Span::new(s, style)],
            |_, off| at + off,
            (prefix, next),
            w,
            false,
        );
    }

    pub fn wrap(
        &mut self,
        runs: &[Span],
        source: impl Fn(usize, usize) -> usize,
        (prefix, next): (&Row, &Row),
        w: u16,
        prose: bool,
    ) {
        let w = w.max(1);
        let joined: String;
        let text = if let [run] = runs {
            run.text.as_str()
        } else {
            joined = runs.iter().map(|s| s.text.as_str()).collect();
            &joined
        };
        let indent = width(&next.text(), w);
        let margin = width(&prefix.text(), w).max(indent);
        let inner = if margin < usize::from(w) {
            w - margin as u16
        } else {
            w
        };
        let mut i = 0;
        let mut start = 0;
        let mut hard = spans(text, inner);
        let mut soft = flow(text, inner);
        let ranges = std::iter::from_fn(|| if prose { soft.next() } else { hard.next() });
        let mut prev: Option<Range<usize>> = None;
        for (j, r) in ranges.enumerate() {
            // A trailing newline leaves an empty row at the end of the last span.
            while i + 1 < runs.len() && start + runs[i].text.len() <= r.start {
                start += runs[i].text.len();
                i += 1;
            }
            let at = source(i, r.start - start);
            let mut row = if inner == w {
                Row::default()
            } else if j == 0 {
                prefix.clone()
            } else {
                next.clone()
            };
            row.prose = prose;
            row.prefix = row.spans.iter().map(|s| s.text.len()).sum();
            if inner != w && (j != 0 || prefix == next) {
                row.continuation.indent = indent as u16;
            }
            if let Some(last) = prev {
                row.join(text, last, r.clone());
            }
            prev = Some(r.clone());
            // Wrapping already chose grapheme boundaries. Printable ASCII
            // needs neither glyph substitution nor cross-span clustering.
            let line = &text[r.clone()];
            if !line.is_empty() && printable_ascii(line) {
                let mut pos = r.start;
                while start + runs[i].text.len() < r.end {
                    start += runs[i].text.len();
                    row.push(&text[pos..start], runs[i].style);
                    pos = start;
                    i += 1;
                }
                row.push(&text[pos..r.end], runs[i].style);
                self.push(row, at);
                continue;
            }
            row.push_glyphs(line, inner, |off| {
                while runs
                    .get(i)
                    .is_some_and(|s| start + s.text.len() <= off + r.start)
                {
                    start += runs[i].text.len();
                    i += 1;
                }
                runs[i].style
            });
            self.push(row, at);
        }
    }
}

// Only the unpublished suffix is available here. Undo soft wraps within
// that suffix, preserving styled runs and hard breaks (including blank rows).
pub(super) fn reflow(rows: impl Iterator<Item = Row>, w: u16) -> VecDeque<Row> {
    let mut rows = rows.peekable();
    let mut out = Rows::default();
    while let Some(first) = rows.next() {
        let mut body = Row::default();
        let prefix = split_prefix(&first, &mut body);
        let mut next = None;
        while let Some(row) = rows.next_if(|r| r.wrap != Wrap::Break) {
            // The gap also counts trailing spaces already in the rendered row.
            let gap = row.continuation.gap.unwrap_or(0);
            if first.prose && gap != 0 {
                let trailing = body
                    .spans
                    .iter()
                    .rev()
                    .flat_map(|s| s.text.bytes().rev())
                    .take(gap)
                    .take_while(|&b| b == b' ')
                    .count();
                let style = body.spans.last().map_or_default(|s| s.style);
                body.push(&" ".repeat(gap.saturating_sub(trailing)), style);
            }
            let rail = split_prefix(&row, &mut body);
            next.get_or_insert(rail);
        }
        // A single-row list item has no continuation to sample. Hang
        // new rows under its text rather than repeating the bullet.
        let next = next.unwrap_or_else(|| {
            if first.prefix != 0 && first.continuation.indent == 0 {
                Row::plain(" ".repeat(width(&prefix.text(), w)), Default::default())
            } else {
                prefix.clone()
            }
        });
        out.wrap(&body.spans, |_, _| 0, (&prefix, &next), w, first.prose);
    }
    out.rows.into()
}

fn split_prefix(row: &Row, body: &mut Row) -> Row {
    let mut prefix = Row::default();
    let mut left = row.prefix;
    for span in &row.spans {
        let n = left.min(span.text.len());
        prefix.push(&span.text[..n], span.style);
        body.push(&span.text[n..], span.style);
        left -= n;
    }
    prefix
}

pub(crate) fn flow(s: &str, w: u16) -> impl Iterator<Item = Range<usize>> {
    let mut start = Some(0);
    std::iter::from_fn(move || flow_row(s, w, &mut start))
}

pub(super) fn flow_row(s: &str, w: u16, start: &mut Option<usize>) -> Option<Range<usize>> {
    let w = w.max(1);
    let at = start.take()?;
    let s = &s[at..];
    let mut col = 0;
    let mut space = None;
    let mut word = false;
    for (i, g) in s.grapheme_indices(true) {
        if matches!(g, "\n" | "\r\n") {
            *start = Some(at + i + g.len());
            return Some(at..at + i);
        }
        let sep = wrap_space(g);
        if sep && word && !s[..i].ends_with(' ') {
            space = Some(i);
        }
        let n = wrap_cells(g, w, col);
        if col + n > usize::from(w) {
            let end = space.unwrap_or(i);
            let rest = space.map_or(&s[end..], |_| s[end..].trim_start_matches(' '));
            if let Some(next) = rest
                .strip_prefix("\r\n")
                .or_else(|| rest.strip_prefix('\n'))
            {
                *start = Some(at + s.len() - next.len());
            } else if !rest.is_empty() {
                *start = Some(at + s.len() - rest.len());
            }
            return Some(at..at + end);
        }
        // Only ASCII spaces can be elided and restored as selection
        // padding. Keep tabs and Unicode separators in the source range.
        if sep && word && g != " " {
            space = Some(i + g.len());
        }
        word |= !sep;
        col += n;
    }
    Some(at..at + s.len())
}
