use crate::layout::{glyph, graphemes};
pub use crossterm::style::Color;

mod modes;
mod output;
mod presentation;
pub use modes::Modes;
pub use output::{
    CLIPBOARD_LIMIT, InlineMark, ProgramResume, PublicationStatus, PublicationUnit, ResumeCommand,
};
#[cfg(feature = "frame-observer")]
pub use output::{FrameStamp, PresentationOutcome, observe_frames};
pub use output::{ProgramStatus, ShadowDiff, WriteStatus};
pub use presentation::Presentation;

pub fn terminal_size(w: u16, h: u16) -> (u16, u16) {
    if w == 0 || h == 0 { (80, 24) } else { (w, h) }
}

pub fn geometry(w: u16, h: u16) -> (u16, u16) {
    let (w, h) = terminal_size(w, h);
    (w.min(512), h.min(256))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Style {
    pub surface: crate::style::Surface,
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub reverse: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

fn padded_width(w: u16, pad: u16) -> u16 {
    w.saturating_sub(pad.saturating_mul(2))
}

fn glyphs<E>(
    spans: &[Span],
    w: u16,
    mut f: impl FnMut(u16, &str, usize, Style) -> Result<(), E>,
) -> Result<(), E> {
    let mut col = 0;
    let mut emit = |g: &str, style| -> Result<bool, E> {
        if matches!(g, "\n" | "\r\n") {
            return Ok(false);
        }
        let (g, n) = glyph(g, w, col);
        if col + n > usize::from(w) {
            return Ok(false);
        }
        if n != 0 {
            f(col as u16, g, n, style)?;
            col += n;
        }
        Ok(true)
    };
    if let [span] = spans {
        for (_, g) in graphemes(&span.text) {
            if !emit(g, span.style)? {
                break;
            }
        }
    } else {
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        let mut runs = spans.iter().scan(0, |end, s| {
            *end += s.text.len();
            Some((*end, s.style))
        });
        let mut run = runs.next();
        for (i, g) in graphemes(&text) {
            while run.is_some_and(|(end, _)| end <= i) {
                run = runs.next();
            }
            if let Some((_, style)) = run
                && !emit(g, style)?
            {
                break;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cell {
    pub ch: char,
    pub width: u8,
    pub style: Style,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            width: 1,
            style: Style::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Continuation {
    pub indent: u16,
    pub gap: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    w: u16,
    h: u16,
    cells: Vec<Cell>,
    extra: std::collections::HashMap<usize, String>,
    cursor: Option<(u16, u16)>,
    focus: Option<u64>,
    continuations: Vec<Continuation>,
}

impl Frame {
    pub fn new(w: u16, h: u16) -> Self {
        let (w, h) = geometry(w, h);
        Self {
            w,
            h,
            cells: vec![Cell::default(); usize::from(w) * usize::from(h)],
            extra: Default::default(),
            cursor: None,
            focus: None,
            continuations: vec![Continuation::default(); usize::from(h)],
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    pub fn continuation(&self, row: usize) -> Continuation {
        self.continuations[row]
    }

    pub fn set_continuation(&mut self, row: u16, mut continuation: Continuation, margin: u16) {
        continuation.indent += margin;
        self.continuations[usize::from(row)] = continuation;
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub(super) fn painted_width(&self, y: u16) -> u16 {
        let row = usize::from(y) * usize::from(self.w);
        self.cells[row..row + usize::from(self.w)]
            .iter()
            .enumerate()
            .rposition(|(x, cell)| *cell != Cell::default() || self.extra.contains_key(&(row + x)))
            .map_or(0, |x| x as u16 + 1)
    }

    /// Physical rows occupied by a hard-lined frame after a width shrink.
    pub fn reflow_rows(&self, rows: std::ops::Range<u16>, width: u16) -> usize {
        rows.map(|y| {
            let caret = self
                .cursor
                .filter(|&(_, row)| row == y)
                .map_or(1, |(x, _)| x + 1);
            usize::from(self.painted_width(y).max(caret).div_ceil(width.max(1)))
        })
        .sum()
    }

    pub fn same_rows(&self, other: &Self, rows: std::ops::Range<u16>) -> bool {
        let w = usize::from(self.w);
        let r = usize::from(rows.start) * w..usize::from(rows.end) * w;
        let lines = usize::from(rows.start)..usize::from(rows.end);
        self.size() == other.size()
            && self.continuations[lines.clone()] == other.continuations[lines]
            && self.cells[r.clone()] == other.cells[r.clone()]
            && self
                .extra
                .keys()
                .chain(other.extra.keys())
                .filter(|i| r.contains(i))
                .all(|i| self.extra.get(i) == other.extra.get(i))
    }

    pub fn reverse(&mut self, range: std::ops::Range<usize>) {
        for cell in &mut self.cells[range] {
            cell.style.reverse = true;
        }
    }

    pub fn push_cell(&self, i: usize, text: &mut String) {
        if let Some(g) = self.extra.get(&i) {
            text.push_str(g);
        } else if self.cells[i].width != 0 {
            text.push(self.cells[i].ch);
        }
    }

    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.cursor
    }

    pub fn set_cursor(&mut self, cursor: Option<(u16, u16)>) {
        self.cursor = cursor.filter(|&(x, y)| x < self.w && y < self.h);
    }

    pub fn reset(&mut self, w: u16, h: u16) {
        (self.w, self.h) = geometry(w, h);
        self.continuations.clear();
        self.continuations
            .resize(usize::from(self.h), Continuation::default());
        self.cells.clear();
        self.cells
            .resize(usize::from(self.w) * usize::from(self.h), Cell::default());
        self.extra.clear();
        self.cursor = None;
        self.focus = None;
    }

    pub fn clear(&mut self) {
        self.continuations.fill(Continuation::default());
        self.cells.fill(Cell::default());
        self.extra.clear();
        self.cursor = None;
        self.focus = None;
    }

    pub fn put_str(&mut self, x: u16, y: u16, s: &str, style: Style) {
        self.put_str_width(x, y, s, style, self.w.saturating_sub(x));
    }

    pub fn put_str_width(&mut self, x: u16, y: u16, s: &str, style: Style, width: u16) {
        self.put_spans(x, y, &[Span::new(s, style)], width);
    }

    pub fn put_spans(&mut self, x: u16, y: u16, spans: &[Span], width: u16) {
        self.paint_spans(x, y, spans, width, false);
    }

    pub fn put_row(&mut self, pad: u16, y: u16, spans: &[Span], marked: bool) {
        self.paint_spans(pad, y, spans, padded_width(self.w, pad), marked);
    }

    fn paint_spans(&mut self, x: u16, y: u16, spans: &[Span], width: u16, marked: bool) {
        if y >= self.h {
            return;
        }
        let row = usize::from(y) * usize::from(self.w);
        let Ok(()) = glyphs::<std::convert::Infallible>(
            spans,
            width.min(self.w.saturating_sub(x)),
            |col, g, w, mut style| {
                style.reverse |= marked;
                let x = x + col;
                let i = row + usize::from(x);
                for j in i..i + w {
                    self.erase(j);
                }
                if g.as_bytes().iter().all(|&b| b == b' ') {
                    self.cells[i..i + w].fill(Cell {
                        style,
                        ..Cell::default()
                    });
                    return Ok(());
                }
                if let Some(ch) = g.chars().next() {
                    self.cells[i] = Cell {
                        ch,
                        width: w as u8,
                        style,
                    };
                    if ch.len_utf8() != g.len() {
                        self.extra.insert(i, g.into());
                    }
                }
                for cell in &mut self.cells[i + 1..i + w] {
                    *cell = Cell {
                        ch: ' ',
                        width: 0,
                        style,
                    };
                }
                Ok(())
            },
        );
    }

    fn erase(&mut self, mut i: usize) {
        while self.cells[i].width == 0 {
            i -= 1;
        }
        let end = i + usize::from(self.cells[i].width);
        self.cells[i..end].fill(Cell::default());
        self.extra.remove(&i);
    }
}
