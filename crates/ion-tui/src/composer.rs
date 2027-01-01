use std::{collections::VecDeque, ops::Range, sync::Arc};

use unicode_segmentation::UnicodeSegmentation;

use crate::Key;

mod layout;
mod paste;
use layout::{Layout, RowAffinity};
use paste::{Fold, Projection};
const UNDO_LIMIT: usize = 50;
const UNDO_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Default)]
enum Literal {
    #[default]
    No,
    UntilEdit,
    Recall,
    Prefix(u8),
}

struct Undo {
    folds: Vec<Fold>,
    range: Range<usize>,
    text: Box<str>,
    caret: usize,
    affinity: RowAffinity,
    literal: Literal,
}

impl Undo {
    fn bytes(&self) -> usize {
        size_of::<Self>() + self.text.len() + paste::bytes(&self.folds)
    }
}

#[derive(Default)]
pub struct Composer {
    folds: Vec<Fold>,
    projection: Projection,
    text: String,
    caret: usize,
    layout: Layout,
    affinity: RowAffinity,
    history: VecDeque<(HistoryEntry, Origin)>,
    browsing: Option<Browse>,
    literal: Literal,
    rev: u64,
    paste_discarded: bool,
    before_history: Option<(usize, RowAffinity)>,
    undo: VecDeque<Undo>,
    undo_bytes: usize,
    last: Edit,
    kills: kill::Ring,
}

#[derive(Default)]
enum Edit {
    #[default]
    Other,
    Typing,
    Kill,
    Yank {
        range: Range<usize>,
        original: Literal,
    },
    Jump {
        backward: bool,
    },
}

// Undo ranges refer to one particular draft, never to a recalled entry.
struct Browse {
    folds: Vec<Fold>,
    index: Option<usize>,
    preview: HistoryEntry,
    paste_discarded: bool,
    text: String,
    caret: usize,
    affinity: RowAffinity,
    literal: Literal,
    undo: VecDeque<Undo>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Replay,
    Live,
    Refused,
}

/// Immutable recall identity. A picker may outlive eviction from the history ring.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HistoryEntry {
    text: Arc<str>,
    literal: bool,
}

impl HistoryEntry {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn literal(&self) -> bool {
        self.literal
    }

    pub fn is_prompt(&self) -> bool {
        self.literal || command_prefix(&self.text).is_none()
    }
}

impl Composer {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Even an empty editor can have a parked draft or an undoable deletion.
    pub fn has_draft(&self) -> bool {
        !self.text.is_empty() || self.browsing.is_some() || self.can_undo()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// A rejected paste leaves the buffer intact, but unsafe to submit.
    /// This belongs to the draft, including while parked under a recall.
    pub fn discard_paste(&mut self) {
        self.paste_discarded = true;
    }

    pub fn paste_discarded(&self) -> bool {
        self.paste_discarded
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn remember(&mut self, text: String) -> Result<(), String> {
        self.remember_as(text, false, Origin::Live)
    }

    pub fn literal(&self) -> bool {
        command_prefix(&self.text).is_some() && !matches!(self.effective_literal(), Literal::No)
    }

    fn effective_literal(&self) -> Literal {
        if !matches!(self.literal, Literal::Recall)
            && !self.folds.is_empty()
            && let Some(prefix) = command_prefix(&self.text)
        {
            return Literal::Prefix(prefix);
        }
        self.literal
    }

    pub fn hold_prompt(&mut self, text: &str) {
        self.insert(text);
        self.literal = match command_prefix(&self.text) {
            Some(b'/') => Literal::UntilEdit,
            Some(prefix) => Literal::Prefix(prefix),
            None => Literal::No,
        };
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn protect_prompt(&mut self) {
        self.literal = command_prefix(&self.text).map_or(Literal::No, Literal::Prefix);
    }

    pub fn remember_prompt(&mut self, text: String) -> Result<(), String> {
        let literal = command_prefix(&text).is_some();
        self.remember_as(text, literal, Origin::Live)
    }

    /// Unlike accepted input, a refusal has no journal or workspace copy.
    pub fn remember_refused(&mut self, text: String, prompt: bool) -> Result<(), String> {
        let literal = prompt && command_prefix(&text).is_some();
        self.remember_as(text, literal, Origin::Refused)
    }

    /// Seed recall from an older transcript without displacing live input.
    pub fn replay_input(&mut self, text: String, prompt: bool) {
        let literal = prompt && command_prefix(&text).is_some();
        let _ = self.remember_as(text, literal, Origin::Replay);
    }

    fn remember_as(&mut self, text: String, literal: bool, origin: Origin) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err(text);
        }
        let entry = HistoryEntry {
            text: text.into(),
            literal,
        };
        if let Some(old) = self.history.iter().rposition(|(item, _)| item == &entry) {
            if origin == Origin::Replay && self.history[old].1 != Origin::Replay {
                return Ok(());
            }
            self.history.remove(old);
        }
        if origin == Origin::Replay {
            // Transcript pages arrive oldest first, interleaved with newer local input.
            let end = self
                .history
                .partition_point(|(_, source)| *source == Origin::Replay);
            self.history.insert(end, (entry, origin));
        } else {
            self.history.push_back((entry, origin));
        }
        while self.history.len() > Self::HISTORY_LIMIT {
            if self.history.pop_front().is_none() {
                break;
            }
        }
        self.reindex_preview();
        Ok(())
    }

    fn reindex_preview(&mut self) {
        // A commit or switch can move or evict the entry being browsed. Suggestions
        // outside the ring must stay detached even if their text matches.
        if let Some(browse) = &mut self.browsing
            && browse.index.is_some()
        {
            browse.index = self
                .history
                .iter()
                .rposition(|(item, _)| item == &browse.preview);
        }
    }

    /// Submit the visible buffer, not the draft parked behind a history preview.
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.folds.clear();
        self.projection = Projection::default();
        if self.restore_draft() {
            return text;
        }
        self.clear_undo();
        self.paste_discarded = false;
        self.caret = 0;
        self.literal = Literal::No;
        self.rev += 1;
        self.reset_motion();
        text
    }

    pub fn insert(&mut self, text: &str) {
        self.replace(self.caret..self.caret, text);
    }

    pub fn clear(&mut self) {
        self.replace(0..self.text.len(), "");
    }

    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        self.edit(range, text, false, self.effective_literal());
    }

    fn edit(&mut self, range: Range<usize>, text: &str, typing: bool, original: Literal) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        let at = range.start + text.len();
        let bytes = size_of::<Undo>() + range.len() + paste::bytes(&self.folds);
        // A space starts the next undo unit. Never absorb a paste, motion or deletion.
        if typing
            && matches!(self.last, Edit::Typing)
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
                folds: self.folds.clone(),
                range: range.start..at,
                text: self.text[range.clone()].into(),
                caret: self.caret,
                affinity: self.affinity,
                literal: self.literal,
            });
            self.undo_bytes += bytes;
        }
        self.apply_edit(range, text, None);
        if typing {
            self.last = Edit::Typing;
        }
        // Recall intent survives deleting and retyping the prefix. Clearing
        // the draft starts fresh, unless the exact literal entry is restored.
        self.literal = match original {
            Literal::Recall if !self.text.is_empty() => Literal::Recall,
            Literal::Prefix(p) if command_prefix(&self.text) == Some(p) => original,
            _ if self
                .browsing
                .as_ref()
                .is_some_and(|b| b.preview.literal && b.preview.text() == self.text) =>
            {
                Literal::Recall
            }
            _ => Literal::No,
        };
        self.caret = self.snap(at, true);
    }

    fn apply_edit(&mut self, range: Range<usize>, text: &str, restore: Option<Vec<Fold>>) {
        self.rev += 1;
        self.paste_discarded = false;
        self.reset_navigation();
        let plain = self.folds.is_empty();
        if let Some(folds) = restore {
            self.folds = folds;
        } else {
            self.shift_folds(range.clone(), text.len());
        }
        // Raw offsets match display offsets only on two unprojected drafts.
        if plain && self.folds.is_empty() {
            self.layout.edited(range.start, self.text.len() - range.end);
        } else {
            self.layout.invalidate();
        }
        self.text.replace_range(range, text);
        self.projection.rebuild(&self.text, &self.folds);
    }

    fn clear_undo(&mut self) {
        self.undo.clear();
        self.undo_bytes = 0;
    }

    /// Return true if restored to the draft, false if kept in local recall.
    pub fn prepend_prompt(&mut self, mut text: String) -> bool {
        // An unchanged history preview isn't the user's draft. If they edited
        // the preview, keep working on it with the original still parked.
        self.cancel_preview();
        // A prompt prefix would turn an unsent command (including local-only
        // !! input) into model text. Keep both routes independently editable.
        if self.command_at(self.text.len()) {
            let _ = self.remember_refused(text, true);
            return false;
        }
        if !self.text.is_empty() {
            text.push_str("\n\n");
        }
        let caret = self.caret + text.len();
        // The queue no longer owns this text. Undo must not discard it or
        // apply an old edit at an offset in the newly restored prefix.
        self.clear_undo();
        self.reset_motion();
        self.rev += 1;
        self.shift_folds(0..0, text.len());
        text.push_str(&self.text);
        self.text = text;
        self.projection.rebuild(&self.text, &self.folds);
        self.protect_prompt();
        self.caret = self.snap(caret, true);
        true
    }

    pub fn restore_command(&mut self, text: String) -> Result<(), String> {
        // Even an empty editor can own a parked draft or an undoable deletion.
        if self.has_draft() {
            return Err(text);
        }
        // Restoration is not a submission or a new user edit. Preserve a
        // discarded paste that arrived while admission was pending.
        self.prepend_prompt(text);
        self.literal = Literal::No;
        Ok(())
    }

    pub fn cancel_jump(&mut self) {
        if matches!(self.last, Edit::Jump { .. }) {
            self.last = Edit::Other;
        }
    }

    fn jump(&mut self, c: char, backward: bool) {
        // Search editable spans independently: neither hidden paste bytes
        // nor the synthetic label are character destinations.
        let search = if backward {
            0..self.caret
        } else {
            self.next()..self.text.len()
        };
        let mut matches = (0..=self.folds.len()).filter_map(|i| {
            let start = if i == 0 { 0 } else { self.folds[i - 1].raw.end };
            let end = self.folds.get(i).map_or(self.text.len(), |f| f.raw.start);
            let start = start.max(search.start);
            let end = end.min(search.end);
            if start >= end {
                return None;
            }
            let mut chars = self.text[start..end].grapheme_indices(true);
            let hit = |(_, g): &(usize, &str)| g.starts_with(c);
            let (offset, _) = if backward {
                chars.rfind(hit)
            } else {
                chars.find(hit)
            }?;
            Some(start + offset)
        });
        let found = if backward {
            matches.next_back()
        } else {
            matches.next()
        };
        if let Some(i) = found {
            self.caret = i;
            self.affinity = RowAffinity::Leading;
        }
    }

    pub fn key(&mut self, key: Key) -> bool {
        if key != Key::Up {
            self.before_history = None;
        }
        if !matches!(key, Key::Up | Key::Down) {
            self.layout.reset_column();
        }
        if let Key::Char(c) = key {
            if let Edit::Jump { backward } = self.last {
                self.last = Edit::Other;
                self.jump(c, backward);
                return true;
            }
            self.edit(
                self.caret..self.caret,
                c.encode_utf8(&mut [0; 4]),
                true,
                self.effective_literal(),
            );
            return true;
        }
        let previous = std::mem::take(&mut self.last);
        match key {
            Key::Ctrl(']') | Key::JumpBack => {
                if !matches!(previous, Edit::Jump { .. }) {
                    self.last = Edit::Jump {
                        backward: key == Key::JumpBack,
                    };
                }
            }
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
                self.kill(self.word_left(), previous);
            }
            Key::DeleteWordForward | Key::AltChar('d') => {
                self.kill(self.word_right(), previous);
            }
            Key::Ctrl('a') => {
                self.caret = self.line_start();
                self.affinity = RowAffinity::Leading;
            }
            Key::Ctrl('e') => {
                self.caret = self.line_end();
                self.affinity = RowAffinity::Leading;
            }
            Key::Ctrl('k') => {
                let end = self.line_end();
                let end = if end == self.caret { self.next() } else { end };
                self.kill(end, previous);
            }
            Key::Ctrl('u') => {
                let start = self.line_start();
                let start = if start == self.caret {
                    self.prev()
                } else {
                    start
                };
                self.kill(start, previous);
            }
            Key::Ctrl('y') => self.yank(self.caret..self.caret, self.effective_literal()),
            Key::AltChar('y') => self.cycle_yank(previous),
            Key::Ctrl('-' | 'z') => {
                let Some(edit) = self.undo.pop_back() else {
                    return self.restore_draft();
                };
                self.undo_bytes -= edit.bytes();
                self.apply_edit(edit.range, &edit.text, Some(edit.folds));
                self.caret = edit.caret;
                self.affinity = edit.affinity;
                self.literal = edit.literal;
            }
            Key::Backspace if self.caret != 0 => self.replace(self.prev()..self.caret, ""),
            Key::Delete | Key::Ctrl('d') if self.caret < self.text.len() => {
                self.replace(self.caret..self.next(), "")
            }
            Key::Home | Key::End => self.edge(key == Key::Home),
            Key::Up => self.vertical(false),
            Key::Down => self.vertical(true),
            _ => return false,
        }
        true
    }

    fn prev(&self) -> usize {
        let (left, _) = self.neighbors(self.caret);
        let start = left.map_or(0, |f| f.raw.end);
        self.text[start..self.caret]
            .grapheme_indices(true)
            .next_back()
            .map_or_else(|| left.map_or(0, |f| f.raw.start), |(i, _)| start + i)
    }

    fn next(&self) -> usize {
        let (_, right) = self.neighbors(self.caret);
        let end = right.map_or(self.text.len(), |f| f.raw.start);
        self.text[self.caret..end]
            .graphemes(true)
            .next()
            .map_or_else(
                || right.map_or(end, |f| f.raw.end),
                |g| self.caret + g.len(),
            )
    }

    fn line_start(&self) -> usize {
        let text = self.projection.visible(&self.text);
        let at = self.projection.display(self.caret);
        self.projection
            .original(text[..at].rfind('\n').map_or(0, |i| i + 1), false)
    }

    fn line_end(&self) -> usize {
        let text = self.projection.visible(&self.text);
        let at = self.projection.display(self.caret);
        let tail = &text[at..];
        self.projection.original(
            tail.find('\n').map_or(text.len(), |i| {
                at + tail[..i].strip_suffix('\r').map_or(i, str::len)
            }),
            true,
        )
    }

    fn snap(&self, at: usize, forward: bool) -> usize {
        // Folded pastes are atomic even when their hidden bytes would
        // combine with an adjacent grapheme in the raw prompt.
        let (left, right) = self.neighbors(at);
        let start = left.map_or(0, |f| f.raw.end);
        let end = right.map_or(self.text.len(), |f| f.raw.start);
        if let Some(fold) = right
            && at > fold.raw.start
        {
            return if forward {
                fold.raw.end
            } else {
                fold.raw.start
            };
        }
        if at == end || at == start {
            return at;
        }
        let text = &self.text[start..end];
        let mut cursor = unicode_segmentation::GraphemeCursor::new(at - start, text.len(), true);
        if cursor.is_boundary(text, 0) == Ok(true) {
            at
        } else if !forward {
            start + cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0)
        } else {
            start
                + cursor
                    .next_boundary(text, 0)
                    .ok()
                    .flatten()
                    .unwrap_or(text.len())
        }
    }

    fn reset_motion(&mut self) {
        self.layout.invalidate();
        self.reset_navigation();
    }

    fn reset_navigation(&mut self) {
        self.last = Edit::Other;
        self.layout.reset_column();
        self.affinity = RowAffinity::Leading;
        self.before_history = None;
    }

    fn vertical(&mut self, down: bool) {
        if self.step(down) {
            return;
        }
        // Once edited, the recall is a draft too. Navigating history would
        // discard its text and undo stack; the original draft is still parked.
        if self.edited_recall() {
            self.edge(!down);
            return;
        }
        // Clearing a recall starts browsing from the newest entry again,
        // without replacing the draft parked beneath it.
        let index = self
            .browsing
            .as_ref()
            .filter(|_| !self.text.is_empty())
            .and_then(|b| b.index);
        if down {
            if let Some(i) = index
                && i + 1 < self.history.len()
            {
                self.recall(i + 1, true);
            } else if !self.restore_draft() {
                self.caret = self.text.len();
                self.affinity = RowAffinity::Leading;
            }
        } else if self.caret != 0 && self.browsing.is_none() {
            self.before_history = Some((self.caret, self.affinity));
            self.caret = 0;
        } else if let Some(i) = index.unwrap_or(self.history.len()).checked_sub(1) {
            self.recall(i, false);
        }
    }

    pub const HISTORY_LIMIT: usize = 200;

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.reindex_preview();
    }

    /// Drop reloadable recall when parking the composer, without losing unsent
    /// work or accepted command/template invocations when persistence is off.
    /// Return whether the editor still has session-local state to preserve.
    pub fn park_history(&mut self, keep_commands: bool) -> bool {
        self.history.retain(|(entry, source)| {
            *source == Origin::Refused
                || (keep_commands && !entry.literal && entry.text.trim_start().starts_with('/'))
        });
        self.reindex_preview();
        self.has_draft() || self.has_cuts() || !self.history.is_empty()
    }

    pub fn history(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.history.iter().rev().map(|(entry, _)| entry)
    }

    pub fn browsing(&self) -> bool {
        self.browsing.is_some()
    }

    pub fn previewing(&self) -> bool {
        self.browsing
            .as_ref()
            .is_some_and(|saved| saved.preview.text() == self.text)
    }

    pub fn edited_recall(&self) -> bool {
        self.browsing() && !self.text.is_empty() && !self.previewing()
    }

    pub fn cancel_preview(&mut self) -> bool {
        !self.edited_recall() && self.restore_draft()
    }

    /// Park the current draft for a suggested prompt. Never replace an edited
    /// recall: its original draft already occupies the parking slot.
    pub fn suggest_prompt(&mut self, text: String) -> bool {
        self.suggest(text, true)
    }

    /// Offer an editable command without treating a parked draft as arguments.
    pub fn suggest_command(&mut self, text: String) -> bool {
        if self.has_draft() {
            self.suggest(text, false)
        } else {
            self.insert(&text);
            true
        }
    }

    fn suggest(&mut self, text: String, literal: bool) -> bool {
        if self.edited_recall() {
            return false;
        }
        self.preview(
            HistoryEntry {
                text: text.into(),
                literal,
            },
            None,
            true,
        );
        true
    }

    /// Returns false rather than overwriting an edited recall.
    pub fn recall_entry(&mut self, entry: HistoryEntry) -> bool {
        if self.edited_recall() {
            return false;
        }
        let index = self.history.iter().rposition(|(item, _)| item == &entry);
        self.preview(entry, index, true);
        true
    }

    fn recall(&mut self, i: usize, down: bool) {
        self.preview(self.history[i].0.clone(), Some(i), down);
    }

    fn preview(&mut self, entry: HistoryEntry, index: Option<usize>, down: bool) {
        let browse = self.browsing.get_or_insert_with(|| {
            let (caret, affinity) = self
                .before_history
                .take()
                .unwrap_or((self.caret, self.affinity));
            Browse {
                folds: std::mem::take(&mut self.folds),
                index,
                preview: entry.clone(),
                paste_discarded: self.paste_discarded,
                text: std::mem::take(&mut self.text),
                caret,
                affinity,
                literal: self.literal,
                undo: std::mem::take(&mut self.undo),
            }
        });
        self.paste_discarded = false;
        browse.index = index;
        browse.preview = entry.clone();
        self.clear_undo();
        self.reset_motion();
        self.folds.clear();
        self.projection = Projection::default();
        self.text.clear();
        self.text.push_str(entry.text());
        self.caret = if down { self.text.len() } else { 0 };
        self.literal = if entry.literal {
            Literal::Recall
        } else {
            Literal::No
        };
        self.rev += 1;
    }

    fn restore_draft(&mut self) -> bool {
        let Some(saved) = self.browsing.take() else {
            return false;
        };
        self.reset_motion();
        self.text = saved.text;
        self.folds = saved.folds;
        self.projection.rebuild(&self.text, &self.folds);
        self.caret = saved.caret;
        self.affinity = saved.affinity;
        self.literal = saved.literal;
        self.paste_discarded = saved.paste_discarded;
        self.undo = saved.undo;
        self.undo_bytes = self.undo.iter().map(Undo::bytes).sum();
        self.rev += 1;
        true
    }
}

fn command_prefix(text: &str) -> Option<u8> {
    text.trim_start()
        .bytes()
        .next()
        .filter(|b| matches!(b, b'/' | b'!'))
}

mod kill;
mod words;

#[cfg(test)]
mod tests;
