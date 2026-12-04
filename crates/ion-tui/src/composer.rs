use std::{collections::VecDeque, ops::Range};

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key,
    display::{glyph, spans, width},
};

#[derive(Clone, Copy, Default)]
enum RowAffinity {
    #[default]
    Leading,
    Trailing,
}

#[derive(Default)]
pub struct Composer {
    text: String,
    caret: usize,
    wrap_width: u16,
    rows: Vec<Range<usize>>,
    affinity: RowAffinity,
    col: Option<usize>,
    history: VecDeque<String>,
    history_bytes: usize,
    recall: Option<usize>,
    saved: Option<(String, usize)>,
    before_history: Option<usize>,
}

pub(crate) struct EditorRows<'a> {
    pub text: &'a str,
    pub ranges: &'a [Range<usize>],
    pub row: usize,
    pub col: usize,
}

impl Composer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn wrap_width(&self) -> u16 {
        self.wrap_width
    }

    pub fn set_wrap_width(&mut self, w: u16) {
        if self.wrap_width != w.max(1) {
            self.col = None;
            self.wrap_width = w.max(1);
            self.rows.clear();
        }
    }

    pub fn remember(&mut self, text: String) {
        const ENTRIES: usize = 200;
        const BYTES: usize = 512 * 1024;
        if text.len() > BYTES || text.trim().is_empty() || self.history.back() == Some(&text) {
            return;
        }
        while self.history.len() == ENTRIES || self.history_bytes + text.len() > BYTES {
            if let Some(old) = self.history.pop_front() {
                self.history_bytes -= old.len();
            }
            if let Some(i) = self.recall {
                if let Some(i) = i.checked_sub(1) {
                    self.recall = Some(i);
                } else {
                    self.detach();
                }
            }
        }
        self.history_bytes += text.len();
        self.history.push_back(text);
    }

    pub fn take(&mut self) -> String {
        self.caret = 0;
        self.detach();
        std::mem::take(&mut self.text)
    }

    pub fn insert(&mut self, text: &str) {
        self.detach();
        self.text.insert_str(self.caret, text);
        self.caret = self.boundary(self.caret + text.len());
    }

    pub fn key(&mut self, key: Key) -> bool {
        if key != Key::Up {
            self.before_history = None;
        }
        if !matches!(key, Key::Up | Key::Down) {
            self.col = None;
        }
        match key {
            Key::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Key::ShiftEnter | Key::AltEnter => self.insert("\n"),
            Key::Left => {
                self.caret = self.prev();
                self.affinity = RowAffinity::Leading;
            }
            Key::Right => {
                self.caret = self.next();
                self.affinity = RowAffinity::Trailing;
            }
            Key::Backspace if self.caret != 0 => {
                let i = self.prev();
                self.delete(i..self.caret);
            }
            Key::Delete if self.caret < self.text.len() => self.delete(self.caret..self.next()),
            Key::Home | Key::End => {
                let i = self.row();
                let r = &self.rows[i];
                (self.caret, self.affinity) = if key == Key::Home || r.is_empty() {
                    (r.start, RowAffinity::Leading)
                } else {
                    (r.end, RowAffinity::Trailing)
                };
            }
            Key::Up => self.vertical(false),
            Key::Down => self.vertical(true),
            _ => return false,
        }
        true
    }

    pub(crate) fn layout(&mut self) -> EditorRows<'_> {
        let row = self.row();
        let col = width(
            &self.text[self.rows[row].start..self.caret],
            self.wrap_width.max(1),
        );
        EditorRows {
            text: &self.text,
            ranges: &self.rows,
            row,
            col,
        }
    }

    pub(crate) fn visible_rows(&mut self, h: usize) -> usize {
        self.wrap().len().min(h)
    }

    fn wrap(&mut self) -> &[Range<usize>] {
        if self.rows.is_empty() {
            let w = self.wrap_width.max(1);
            self.rows.extend(spans(&self.text, w));
            if self
                .rows
                .last()
                .is_some_and(|r| width(&self.text[r.clone()], w) == usize::from(w))
            {
                let end = self.text.len();
                self.rows.push(end..end);
            }
        }
        &self.rows
    }

    fn row(&mut self) -> usize {
        self.wrap();
        let i = self
            .rows
            .partition_point(|r| r.start <= self.caret)
            .saturating_sub(1);
        if matches!(self.affinity, RowAffinity::Trailing)
            && i != 0
            && self.rows[i - 1].end == self.caret
        {
            i - 1
        } else {
            i
        }
    }

    fn prev(&self) -> usize {
        self.text[..self.caret]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.text[self.caret..]
            .graphemes(true)
            .next()
            .map_or(self.caret, |g| self.caret + g.len())
    }

    fn boundary(&self, at: usize) -> usize {
        let mut cursor = unicode_segmentation::GraphemeCursor::new(at, self.text.len(), true);
        if cursor.is_boundary(&self.text, 0) == Ok(true) {
            at
        } else {
            cursor
                .next_boundary(&self.text, 0)
                .ok()
                .flatten()
                .unwrap_or(self.text.len())
        }
    }

    fn delete(&mut self, r: Range<usize>) {
        self.detach();
        self.caret = r.start;
        self.affinity = RowAffinity::Leading;
        self.text.replace_range(r, "");
        self.caret = self.boundary(self.caret);
    }

    fn detach(&mut self) {
        self.rows.clear();
        self.affinity = RowAffinity::Leading;
        self.col = None;
        self.recall = None;
        self.saved = None;
        self.before_history = None;
    }

    fn vertical(&mut self, down: bool) {
        let i = self.row();
        let rows = &self.rows;
        if down && i + 1 == rows.len() {
            if let Some(n) = self.recall {
                self.recall(n + 1, true);
            } else {
                self.caret = self.text.len();
                self.affinity = RowAffinity::Leading;
            }
            return;
        }
        if !down && i == 0 {
            if self.caret != 0 && self.recall.is_none() {
                self.before_history = Some(self.caret);
                self.caret = 0;
            } else if let Some(n) = self.recall.unwrap_or(self.history.len()).checked_sub(1) {
                if self.recall.is_none() {
                    self.saved = Some((
                        std::mem::take(&mut self.text),
                        self.before_history.take().unwrap_or(self.caret),
                    ));
                }
                self.recall(n, false);
            }
            return;
        }
        let col = *self.col.get_or_insert_with(|| {
            width(
                &self.text[rows[i].start..self.caret],
                self.wrap_width.max(1),
            )
        });
        let i = if down { i + 1 } else { i - 1 };
        let r = &rows[i];
        let mut x = 0;
        self.caret = r.start;
        self.affinity = RowAffinity::Leading;
        for (j, g) in self.text[r.clone()].grapheme_indices(true) {
            x += glyph(g, self.wrap_width.max(1), x).1;
            let end = r.start + j + g.len();
            if x > col {
                break;
            }
            self.caret = end;
            self.affinity = RowAffinity::Trailing;
        }
    }

    fn recall(&mut self, n: usize, down: bool) {
        self.rows.clear();
        self.affinity = RowAffinity::Leading;
        self.col = None;
        if let Some(s) = self.history.get(n) {
            self.text.clone_from(s);
            self.recall = Some(n);
            self.caret = if down { self.text.len() } else { 0 };
        } else if let Some((s, caret)) = self.saved.take() {
            self.text = s;
            self.caret = caret;
            self.recall = None;
        }
    }
}
