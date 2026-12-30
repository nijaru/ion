use std::{mem::size_of, ops::Range};

use ion_tui::layout::{BreakPolicy, graphemes, lines};

use crate::{
    Span, Style,
    display::{glyph, printable_ascii, spans, width},
    screen::Continuation,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Row {
    pub spans: Vec<Span>,
    pub(super) prefix: usize,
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
        for (off, g) in graphemes(line) {
            let (g, n) = glyph(g, inner, col);
            col += n;
            self.push(g, style(off));
        }
    }

    pub(super) fn join(&mut self, text: &str, last: Range<usize>, r: Range<usize>, inner: u16) {
        if text[last.end..r.start].contains('\n') {
            return;
        }
        let end = last.end;
        // Restore spaces lost to reflow or indistinguishable from frame padding.
        let line = &text[last];
        let body = line.trim_end_matches([' ', '\t']);
        let padding = &line[body.len()..];
        let trailing = if padding.contains('\t') {
            // Tabs expand from the preceding content column, capped at the rail's inner edge.
            width(line, inner) - width(body, inner)
        } else {
            padding.len()
        };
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

/// A block is one semantic emission (paragraph, code line, label or table
/// record), not a visual row. Offsets address its unwrapped styled source.
#[derive(Default, Clone, Debug)]
pub(super) struct Checkpoint {
    pub block: usize,
    pub byte: usize,
    // Stacked cells advance in source order. Store a single active column
    // rather than copying a potentially unbounded vector for every line.
    pub column: Option<usize>,
    pub cells: Box<[Option<usize>]>,
}

// History uses journal anchors. Only a pending inline publication needs
// exact restart positions, including simultaneous progress in several cells.
#[derive(Default)]
pub(super) struct Trace {
    resume: Checkpoint,
    block: usize,
    pub native: bool,
    pub positions: Vec<Position>,
}

pub(super) struct Position {
    pub start: Checkpoint,
    pub prose: bool,
}

#[derive(Default)]
pub(crate) struct Rows {
    pub rows: Vec<Row>,
    pub starts: Vec<usize>,
    pub(super) trace: Option<Box<Trace>>,
}

#[derive(Clone, Copy)]
pub(super) enum Window {
    All,
    Head(usize),
    Tail(usize),
}

pub(super) fn row_at(starts: &[usize], source: usize, sub_row: usize) -> usize {
    let first = starts.partition_point(|&at| at < source);
    let end = starts.partition_point(|&at| at <= source);
    first.saturating_add(sub_row).min(end.saturating_sub(1))
}

/// Reserve the same margin for the marker and its continuation. If the
/// container would leave no room for content, omit both rails.
pub(super) fn layout_rails<'a>(
    (prefix, next): (&'a Row, &'a Row),
    w: u16,
) -> (u16, impl Fn(bool) -> Row + 'a) {
    let w = w.max(1);
    let indent = width(&next.text(), w);
    let margin = width(&prefix.text(), w).max(indent);
    let inner = if margin < usize::from(w) {
        w - margin as u16
    } else {
        w
    };
    (inner, move |first| {
        if inner == w {
            return Row::default();
        }
        let mut row = if first { prefix } else { next }.clone();
        row.prefix = row.spans.iter().map(|s| s.text.len()).sum();
        if !first || prefix == next {
            row.continuation.indent = indent as u16;
        }
        row
    })
}

impl Rows {
    pub(super) fn recording(resume: Checkpoint, native: bool) -> Self {
        Self {
            trace: Some(Box::new(Trace {
                resume,
                native,
                ..Trace::default()
            })),
            ..Self::default()
        }
    }

    /// Markdown spacing follows logical emissions even when a restart skips
    /// the already published prefix without laying it out.
    pub(super) fn emissions(&self) -> usize {
        self.trace.as_ref().map_or(self.rows.len(), |t| t.block)
    }

    pub(super) fn published(&self, block: usize) -> bool {
        self.trace.as_ref().is_some_and(|t| block < t.resume.block)
    }

    pub(super) fn begin_block(&mut self) -> Checkpoint {
        let Some(trace) = &mut self.trace else {
            return Checkpoint::default();
        };
        let block = trace.block;
        trace.block += 1;
        if block == trace.resume.block {
            trace.resume.clone()
        } else {
            Checkpoint {
                block,
                ..Checkpoint::default()
            }
        }
    }

    pub fn push(&mut self, row: Row, at: usize) {
        let checkpoint = self.begin_block();
        self.emit(row, at, checkpoint);
    }

    pub(super) fn emit(&mut self, row: Row, at: usize, start: Checkpoint) {
        self.record(
            row,
            at,
            Position {
                start,
                prose: false,
            },
        );
    }

    fn record(&mut self, row: Row, at: usize, position: Position) {
        if let Some(trace) = &mut self.trace {
            if position.start.block < trace.resume.block {
                return;
            }
            trace.positions.push(position);
        }
        self.rows.push(row);
        self.starts
            .push(at.max(self.starts.last().copied().unwrap_or(0)));
    }

    // Preserve the styled source before word wrapping can discard spaces.
    // A partially published fixed block must stay fixed even after uncapping.
    pub(super) fn publish_prose(&mut self, runs: &mut Vec<Span>, at: usize) -> bool {
        let Some(trace) = &self.trace else {
            return false;
        };
        if !trace.native
            || trace.block == trace.resume.block && trace.resume.byte != 0
            || !ion_tui::screen::PublicationUnit::eligible(runs)
        {
            return false;
        }
        let start = self.begin_block();
        let row = Row {
            spans: std::mem::take(runs),
            ..Row::default()
        };
        self.record(row, at, Position { start, prose: true });
        true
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
        rails: (&Row, &Row),
        w: u16,
        prose: bool,
    ) {
        let policy = if prose {
            BreakPolicy::Prose
        } else {
            BreakPolicy::Literal
        };
        self.wrap_selected(runs, source, rails, w, policy, Window::All);
    }

    /// Select visual ranges once, before rendering glyphs or clipping labels.
    pub(super) fn wrap_selected(
        &mut self,
        runs: &[Span],
        source: impl Fn(usize, usize) -> usize,
        rails: (&Row, &Row),
        w: u16,
        policy: BreakPolicy,
        window: Window,
    ) -> bool {
        let mut checkpoint = self.begin_block();
        if self.published(checkpoint.block) {
            return false;
        }
        let joined: String;
        let text = if let [run] = runs {
            run.text.as_str()
        } else {
            joined = runs.iter().map(|s| s.text.as_str()).collect();
            &joined
        };
        let (inner, prefixed) = layout_rails(rails, w);
        let mut i = 0;
        let mut start = 0;
        let offset = checkpoint.byte;
        let mut ranges = lines(&text[offset..], inner, policy);
        let mut tail = std::collections::VecDeque::new();
        let mut clipped = false;
        let limit = match window {
            Window::Tail(n) if offset == 0 => {
                for line in &mut ranges {
                    if tail.len() == n {
                        tail.pop_front();
                        clipped = true;
                    }
                    tail.push_back(line);
                }
                n
            }
            Window::Head(n) => n,
            _ => usize::MAX,
        };
        let mut prev: Option<Range<usize>> = None;
        let mut selected = tail.into_iter().chain(ranges);
        for line in selected.by_ref().take(limit) {
            let r = offset + line.range.start..offset + line.range.end;
            let first = checkpoint.byte == 0;
            // A trailing newline leaves an empty row at the end of the last span.
            while i + 1 < runs.len() && start + runs[i].text.len() <= r.start {
                start += runs[i].text.len();
                i += 1;
            }
            let at = source(i, r.start - start);
            let mut row = prefixed(first);
            if let Some(last) = prev {
                row.join(text, last, r.clone(), inner);
            }
            prev = Some(r.clone());
            // Wrapping already chose grapheme boundaries. Printable ASCII
            // needs neither glyph substitution nor cross-span clustering.
            let consumed_to = offset + line.consumed_to;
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
            } else {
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
            }
            self.emit(row, at, checkpoint.clone());
            checkpoint.byte = consumed_to;
        }
        clipped || selected.next().is_some()
    }
}

pub(crate) fn flow(s: &str, w: u16) -> impl Iterator<Item = Range<usize>> {
    lines(s, w, BreakPolicy::Prose).map(|line| line.range)
}
