use super::{Composer, Edit};
use crate::layout::{BreakPolicy, glyph, graphemes, line, width};
use std::ops::Range;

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
            let first = reflow_start(text, rows, prefix, w);
            let start = rows[first].start;
            let tail = text.len() - suffix;
            let old_tail = last.end - suffix;
            let mut changed = Vec::new();
            let mut after = rows.len();
            let mut i = first;
            for row in wrap_lines(text, start, w, &self.projection) {
                // Equal starts in the unchanged suffix imply identical remaining
                // rows: wrap decisions depend only on text from that start.
                if row.start >= tail {
                    let old = old_tail + (row.start - tail);
                    while i < rows.len() && rows[i].start < old {
                        i += 1;
                    }
                    if i < rows.len() && rows[i].start == old {
                        after = i;
                        break;
                    }
                }
                changed.push(row);
            }
            if old_tail != tail {
                for r in &mut rows[after..] {
                    *r = r.start - old_tail + tail..r.end - old_tail + tail;
                }
            }
            rows.splice(first..after, changed);
        } else if rows.is_empty() {
            rows.extend(wrap_lines(text, 0, w, &self.projection));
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
        for (j, g) in graphemes(&self.projection.visible(&self.text)[r.clone()]) {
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

fn reflow_start(text: &str, rows: &[Range<usize>], prefix: usize, w: u16) -> usize {
    // The last cluster before the edit can absorb new bytes. Skip its row
    // when proving that earlier rows overflow before reaching the edit.
    let before = rows.partition_point(|r| r.start < prefix);
    if text[..prefix].ends_with('\n') {
        return before;
    }
    let mut first = before.saturating_sub(1);
    let mut cells = 0;
    while first > 0 && rows[first - 1].end == rows[first].start {
        first -= 1;
        // A soft break can backtrack from the first overflowing cluster.
        // Count a lower bound independent of tab stops, not just one row.
        for (_, g) in graphemes(&text[rows[first].clone()]) {
            cells += if g == "\t" { 1 } else { glyph(g, w, 0).1 };
            if cells > usize::from(w) {
                return first;
            }
        }
    }
    first
}

fn wrap_lines<'a>(
    text: &'a str,
    start: usize,
    w: u16,
    projection: &'a super::paste::Projection,
) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut next = Some(start);
    std::iter::from_fn(move || {
        let start = next?;
        let row = line(text, start, w, BreakPolicy::Editable);
        // A label has no editable interior. Move it intact to the next row
        // unless it alone is wider than the viewport.
        let before = projection.display(projection.original(row.range.end, false));
        if before > start && before < row.range.end {
            next = Some(before);
            Some(start..before)
        } else {
            next = row.continues.then_some(row.consumed_to);
            Some(row.range)
        }
    })
}
