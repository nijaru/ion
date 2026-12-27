use super::{Composer, Edit};
use crate::display::{glyph, width, wrap_cells, wrap_space};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub(super) struct Layout {
    width: u16,
    rows: Vec<Range<usize>>,
    col: Option<usize>,
    // Unchanged prefix and suffix byte counts across edits since the last wrap.
    unchanged: Option<(usize, usize)>,
}

impl Layout {
    pub(super) fn invalidate(&mut self) {
        self.rows.clear();
        self.unchanged = None;
        self.col = None;
    }

    pub(super) fn edited(&mut self, prefix: usize, suffix: usize) {
        let (left, right) = self.unchanged.get_or_insert((prefix, suffix));
        *left = (*left).min(prefix);
        *right = (*right).min(suffix);
    }

    pub(super) fn reset_column(&mut self) {
        self.col = None;
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum RowAffinity {
    #[default]
    Leading,
    Trailing,
}

pub struct EditorRows<'a> {
    pub text: &'a str,
    pub ranges: &'a [Range<usize>],
    pub row: usize,
    pub col: usize,
}

impl Composer {
    pub(super) fn edge(&mut self, home: bool) {
        let i = self.row();
        let r = &self.layout.rows[i];
        let (at, affinity) = if home || r.is_empty() {
            (r.start, RowAffinity::Leading)
        } else {
            let w = self.layout.width.max(1);
            let hidden = width(&self.projection.visible(&self.text)[r.clone()], w) > usize::from(w);
            (r.end - usize::from(hidden), RowAffinity::Trailing)
        };
        self.caret = self.projection.original(at, !home);
        self.affinity = affinity;
    }

    pub fn wrap_width(&self) -> u16 {
        self.layout.width
    }

    pub fn set_wrap_width(&mut self, w: u16) {
        if self.layout.width != w.max(1) {
            self.layout.width = w.max(1);
            self.layout.invalidate();
        }
    }

    pub fn layout(&mut self) -> EditorRows<'_> {
        let row = self.row();
        let col = self.column(row);
        EditorRows {
            text: self.projection.visible(&self.text),
            ranges: &self.layout.rows,
            row,
            col,
        }
    }

    pub fn visible_rows(&mut self, h: usize) -> usize {
        self.wrap().len().min(h)
    }

    fn wrap(&mut self) -> &[Range<usize>] {
        let text = self.projection.visible(&self.text);
        let w = self.layout.width.max(1);
        let rows = &mut self.layout.rows;
        if let (Some(last), Some((prefix, suffix))) = (rows.last(), self.layout.unchanged.take()) {
            // Only hard breaks isolate wrapping. Include both sides of a
            // deleted newline and any newly inserted lines in the reflow.
            let start = text[..prefix].rfind('\n').map_or(0, |i| i + 1);
            let tail = text.len() - suffix;
            let end = text[tail..].find('\n').map_or(text.len(), |i| tail + i);
            let old_end = last.end - (text.len() - end);
            let first = rows.partition_point(|r| r.start < start);
            let after = rows.partition_point(|r| r.start <= old_end);
            for r in &mut rows[after..] {
                *r = r.start - old_end + end..r.end - old_end + end;
            }
            let mut changed = Vec::new();
            wrap_lines(text, start..end, w, &self.projection, &mut changed);
            rows.splice(first..after, changed);
        } else if rows.is_empty() {
            wrap_lines(text, 0..text.len(), w, &self.projection, rows);
        }
        &self.layout.rows
    }

    fn row(&mut self) -> usize {
        self.wrap();
        let caret = self.projection.display(self.caret);
        let i = self
            .layout
            .rows
            .partition_point(|r| r.start <= caret)
            .saturating_sub(1);
        if matches!(self.affinity, RowAffinity::Trailing)
            && i != 0
            && self.layout.rows[i - 1].end == caret
        {
            i - 1
        } else {
            i
        }
    }

    fn column(&self, row: usize) -> usize {
        let w = self.layout.width.max(1);
        width(
            &self.projection.visible(&self.text)
                [self.layout.rows[row].start..self.projection.display(self.caret)],
            w,
        )
        .min(usize::from(w))
    }

    pub(super) fn step(&mut self, down: bool) -> bool {
        let i = self.row();
        if (down && i + 1 == self.layout.rows.len()) || (!down && i == 0) {
            return false;
        }
        self.move_to_row(i, if down { i + 1 } else { i - 1 });
        true
    }

    pub fn page(&mut self, down: bool, rows: usize) {
        self.last = Edit::Other;
        self.before_history = None;
        let i = self.row();
        let target = if down {
            (i + rows).min(self.layout.rows.len() - 1)
        } else {
            i.saturating_sub(rows)
        };
        self.move_to_row(i, target);
    }

    fn move_to_row(&mut self, from: usize, to: usize) {
        let col = self.layout.col.unwrap_or_else(|| self.column(from));
        self.layout.col = Some(col);
        let r = &self.layout.rows[to];
        let mut x = 0;
        let w = self.layout.width.max(1);
        let mut at = r.start;
        self.affinity = RowAffinity::Leading;
        for (j, g) in self.projection.visible(&self.text)[r.clone()].grapheme_indices(true) {
            x += glyph(g, w, x).1;
            let end = r.start + j + g.len();
            if x > col {
                break;
            }
            at = end;
            self.affinity = RowAffinity::Trailing;
        }
        self.caret = self.projection.original(at, to > from);
    }
}

fn wrap_lines(
    text: &str,
    range: Range<usize>,
    w: u16,
    projection: &super::paste::Projection,
    rows: &mut Vec<Range<usize>>,
) {
    let mut start = range.start;
    for line in text[range].split('\n') {
        let end = start + line.len();
        let visible = if end < text.len() {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };
        wrap_line(visible, start, w, projection, rows, end < text.len());
        start = end + 1;
    }
}

fn wrap_line(
    text: &str,
    base: usize,
    w: u16,
    projection: &super::paste::Projection,
    rows: &mut Vec<Range<usize>>,
    hard_break: bool,
) {
    let mut start = 0;
    loop {
        let mut col = 0;
        let mut split = None;
        let mut word = false;
        let mut space = false;
        let mut end = text.len();
        for (i, g) in text[start..].grapheme_indices(true) {
            let i = start + i;
            let sep = wrap_space(g);
            if word && space && !sep {
                split = Some(i);
            }
            col += wrap_cells(g, w, col);
            if col > usize::from(w) {
                end = if g == " " && word {
                    // A separating space may hang off the row, but remains editable text.
                    i + 1
                } else if sep {
                    // An overflowing separator doesn't push the previous word down.
                    i
                } else {
                    split.unwrap_or(i)
                };
                break;
            }
            word |= !sep;
            space = sep;
        }
        // A folded paste has no editable interior. Move a split label onto
        // its own row so End on the preceding text cannot cross the paste.
        // Labels wider than the viewport must still make progress.
        if end < text.len() {
            let before = projection.display(projection.original(base + end, false));
            if before > base + start {
                end = before - base;
            }
        }
        rows.push(base + start..base + end);
        // Only a hanging space at the end of the draft needs another
        // caret row. A hard break already starts the next line.
        if end == text.len() && (hard_break || col <= usize::from(w)) {
            break;
        }
        start = end;
    }
}
