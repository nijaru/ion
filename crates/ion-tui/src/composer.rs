use std::{collections::VecDeque, ops::Range};

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key,
    display::{glyph, width},
    input::PASTE_LIMIT,
};

#[derive(Clone, Copy, Default)]
enum RowAffinity {
    #[default]
    Leading,
    Trailing,
}

const UNDO_LIMIT: usize = 50;
const UNDO_BYTES: usize = 2 * 1024 * 1024;

struct Undo {
    range: Range<usize>,
    text: Box<str>,
    caret: usize,
    affinity: RowAffinity,
    literal: bool,
}

impl Undo {
    fn bytes(&self) -> usize {
        size_of::<Self>() + self.text.len()
    }
}

#[derive(Default)]
pub struct Composer {
    text: String,
    caret: usize,
    wrap_width: u16,
    rows: Vec<Range<usize>>,
    affinity: RowAffinity,
    col: Option<usize>,
    history: VecDeque<HistoryEntry>,
    history_bytes: usize,
    recall: Option<usize>,
    saved: Option<(String, usize, RowAffinity, bool)>,
    literal: bool,
    rev: u64,
    before_history: Option<(usize, RowAffinity)>,
    undo: VecDeque<Undo>,
    undo_bytes: usize,
    typing: bool,
}

#[derive(PartialEq, Eq)]
struct HistoryEntry {
    text: String,
    literal: bool,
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

    pub fn remember(&mut self, text: String) -> Result<(), String> {
        self.remember_as(text, false)
    }

    pub(crate) fn literal(&self) -> bool {
        self.literal
    }

    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn protect_prompt(&mut self) {
        self.literal = command_prefix(&self.text).is_some();
    }

    pub(crate) fn remember_prompt(&mut self, text: String) -> Result<(), String> {
        let literal = command_prefix(&text).is_some();
        self.remember_as(text, literal)
    }

    fn remember_as(&mut self, text: String, literal: bool) -> Result<(), String> {
        const ENTRIES: usize = 200;
        if text.len() > PASTE_LIMIT || text.trim().is_empty() {
            return Err(text);
        }
        let entry = HistoryEntry { text, literal };
        if self.history.back() == Some(&entry) {
            return Ok(());
        }
        while self.history.len() == ENTRIES || self.history_bytes + entry.text.len() > PASTE_LIMIT {
            if let Some(old) = self.history.pop_front() {
                self.history_bytes -= old.text.len();
            }
            if let Some(i) = self.recall {
                if let Some(i) = i.checked_sub(1) {
                    self.recall = Some(i);
                } else {
                    self.detach();
                }
            }
        }
        self.history_bytes += entry.text.len();
        self.history.push_back(entry);
        Ok(())
    }

    pub fn take(&mut self) -> String {
        self.clear_undo();
        self.caret = 0;
        self.literal = false;
        self.rev += 1;
        self.detach();
        std::mem::take(&mut self.text)
    }

    pub fn insert(&mut self, text: &str) {
        self.replace(self.caret..self.caret, text);
    }

    pub fn paste(&mut self, text: &str) {
        if text.contains('\r') {
            self.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
        } else {
            self.insert(text);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.replace(0..self.text.len(), "");
    }

    pub(crate) fn replace(&mut self, range: Range<usize>, text: &str) {
        self.edit(range, text, false);
    }

    fn edit(&mut self, range: Range<usize>, text: &str, typing: bool) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        let at = range.start + text.len();
        let bytes = size_of::<Undo>() + range.len();
        // A space starts the next undo unit. Never absorb a paste, motion or deletion.
        if typing
            && self.typing
            && !text.starts_with(char::is_whitespace)
            && let Some(last) = self.undo.back_mut()
            && last.range.end == range.start
        {
            last.range.end = at;
        } else if bytes > UNDO_BYTES {
            self.clear_undo();
        } else {
            while self.undo.len() == UNDO_LIMIT || self.undo_bytes + bytes > UNDO_BYTES {
                if let Some(old) = self.undo.pop_front() {
                    self.undo_bytes -= old.bytes();
                }
            }
            self.undo.push_back(Undo {
                range: range.start..at,
                text: self.text[range.clone()].into(),
                caret: self.caret,
                affinity: self.affinity,
                literal: self.literal,
            });
            self.undo_bytes += bytes;
        }
        let prefix = self.literal.then(|| command_prefix(&self.text)).flatten();
        self.rev += 1;
        self.detach();
        self.typing = typing;
        self.text.replace_range(range, text);
        // Editing a recalled prompt must not silently turn it into a command.
        self.literal = prefix.is_some() && prefix == command_prefix(&self.text);
        self.caret = self.boundary(at);
    }

    fn clear_undo(&mut self) {
        self.undo.clear();
        self.undo_bytes = 0;
    }

    pub(crate) fn prepend(&mut self, mut text: String) {
        // Restored prompts aren't user edits, and older inverse ranges refer to the old draft.
        self.clear_undo();
        if !self.text.is_empty() {
            text.push_str("\n\n");
        }
        let caret = self.caret + text.len();
        text.push_str(&self.text);
        self.text = text;
        self.literal = false;
        self.rev += 1;
        self.detach();
        self.caret = self.boundary(caret);
    }

    pub fn key(&mut self, key: Key) -> bool {
        if key != Key::Up {
            self.before_history = None;
        }
        if !matches!(key, Key::Up | Key::Down) {
            self.col = None;
        }
        if !matches!(key, Key::Char(_)) {
            self.typing = false;
        }
        match key {
            Key::Char(c) => self.edit(self.caret..self.caret, c.encode_utf8(&mut [0; 4]), true),
            Key::ShiftEnter | Key::Ctrl('j') => self.insert("\n"),
            Key::Left | Key::Ctrl('b') => {
                self.caret = self.prev();
                self.affinity = RowAffinity::Leading;
            }
            Key::Right | Key::Ctrl('f') => {
                self.caret = self.next();
                self.affinity = RowAffinity::Leading;
            }
            Key::WordLeft | Key::AltChar('b') => {
                self.caret = self.word_left();
                self.affinity = RowAffinity::Leading;
            }
            Key::WordRight | Key::AltChar('f') => {
                self.caret = self.word_right();
                self.affinity = RowAffinity::Leading;
            }
            Key::DeleteWordBack | Key::Ctrl('w') => {
                self.replace(self.word_left()..self.caret, "");
            }
            Key::DeleteWordForward | Key::AltChar('d') => {
                self.replace(self.caret..self.word_right(), "");
            }
            Key::Ctrl('a') => {
                self.caret = self.line_start();
                self.affinity = RowAffinity::Leading;
            }
            Key::Ctrl('e') => {
                self.caret = self.line_end();
                self.affinity = RowAffinity::Trailing;
            }
            Key::Ctrl('k') => {
                let end = self.line_end();
                let end = if end == self.caret { self.next() } else { end };
                self.replace(self.caret..end, "");
            }
            Key::Ctrl('u') => {
                let start = self.line_start();
                let start = if start == self.caret {
                    self.prev()
                } else {
                    start
                };
                self.replace(start..self.caret, "");
            }
            Key::Ctrl('-' | 'z') => {
                let Some(edit) = self.undo.pop_back() else {
                    return false;
                };
                self.undo_bytes -= edit.bytes();
                self.detach();
                self.text.replace_range(edit.range, &edit.text);
                self.caret = edit.caret;
                self.affinity = edit.affinity;
                self.literal = edit.literal;
                self.rev += 1;
            }
            Key::Backspace if self.caret != 0 => self.replace(self.prev()..self.caret, ""),
            Key::Delete | Key::Ctrl('d') if self.caret < self.text.len() => {
                self.replace(self.caret..self.next(), "")
            }
            Key::Home | Key::End => {
                let i = self.row();
                let r = &self.rows[i];
                (self.caret, self.affinity) = if key == Key::Home || r.is_empty() {
                    (r.start, RowAffinity::Leading)
                } else {
                    let w = self.wrap_width.max(1);
                    let hidden = width(&self.text[r.clone()], w) > usize::from(w);
                    (r.end - usize::from(hidden), RowAffinity::Trailing)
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
        let col = self.column(row);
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
            let mut start = 0;
            let mut lines = self.text.split('\n').peekable();
            while let Some(line) = lines.next() {
                let text = if lines.peek().is_some() {
                    line.strip_suffix('\r').unwrap_or(line)
                } else {
                    line
                };
                wrap_line(text, start, w, &mut self.rows);
                start += line.len() + 1;
            }
            if self
                .rows
                .last()
                .is_some_and(|r| width(&self.text[r.clone()], w) >= usize::from(w))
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

    fn column(&self, row: usize) -> usize {
        let w = self.wrap_width.max(1);
        width(&self.text[self.rows[row].start..self.caret], w).min(usize::from(w))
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

    fn line_start(&self) -> usize {
        self.text[..self.caret].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        let tail = &self.text[self.caret..];
        tail.find('\n').map_or(self.text.len(), |i| {
            self.caret + tail[..i].strip_suffix('\r').map_or(i, str::len)
        })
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

    fn detach(&mut self) {
        self.typing = false;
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
                self.before_history = Some((self.caret, self.affinity));
                self.caret = 0;
            } else if let Some(n) = self.recall.unwrap_or(self.history.len()).checked_sub(1) {
                if self.recall.is_none() {
                    let (caret, affinity) = self
                        .before_history
                        .take()
                        .unwrap_or((self.caret, self.affinity));
                    self.saved = Some((
                        std::mem::take(&mut self.text),
                        caret,
                        affinity,
                        self.literal,
                    ));
                }
                self.recall(n, false);
            }
            return;
        }
        let col = self.col.unwrap_or_else(|| self.column(i));
        self.col = Some(col);
        let i = if down { i + 1 } else { i - 1 };
        let r = &rows[i];
        let mut x = 0;
        let w = self.wrap_width.max(1);
        self.caret = r.start;
        self.affinity = RowAffinity::Leading;
        for (j, g) in self.text[r.clone()].grapheme_indices(true) {
            x += glyph(g, w, x).1;
            let end = r.start + j + g.len();
            if x > col {
                break;
            }
            self.caret = end;
            self.affinity = RowAffinity::Trailing;
        }
    }

    fn recall(&mut self, n: usize, down: bool) {
        self.clear_undo();
        self.rows.clear();
        self.affinity = RowAffinity::Leading;
        self.col = None;
        if let Some(entry) = self.history.get(n) {
            self.text.clone_from(&entry.text);
            self.recall = Some(n);
            self.caret = if down { self.text.len() } else { 0 };
            self.literal = entry.literal;
            self.rev += 1;
        } else if let Some((s, caret, affinity, literal)) = self.saved.take() {
            self.text = s;
            self.caret = caret;
            self.affinity = affinity;
            self.literal = literal;
            self.recall = None;
            self.rev += 1;
        }
    }
}

fn command_prefix(text: &str) -> Option<u8> {
    text.trim_start()
        .bytes()
        .next()
        .filter(|b| matches!(b, b'/' | b'!'))
}

fn wrap_line(text: &str, base: usize, w: u16, rows: &mut Vec<Range<usize>>) {
    let mut start = 0;
    loop {
        let mut col = 0;
        let mut split = None;
        let mut word = false;
        let mut space = false;
        let mut end = text.len();
        for (i, g) in text[start..].grapheme_indices(true) {
            let i = start + i;
            let sep = g
                .chars()
                .all(|c| c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{202f}'));
            if word && space && !sep {
                split = Some(i);
            }
            let x = if col == usize::from(w) { 0 } else { col };
            col += glyph(g, w, x).1;
            if col > usize::from(w) {
                end = if g == " " && !space {
                    // A separating space may hang off the row, but remains editable text.
                    i + 1
                } else {
                    split.unwrap_or(i)
                };
                break;
            }
            word |= !sep;
            space = sep;
        }
        rows.push(base + start..base + end);
        if end == text.len() {
            break;
        }
        start = end;
    }
}

mod words;

#[cfg(test)]
mod tests;
