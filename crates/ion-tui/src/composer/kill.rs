use super::{Composer, Edit, PASTE_LIMIT, Range, VecDeque};

struct Cut {
    text: String,
    literal: bool,
}

#[derive(Default)]
pub(super) struct Ring {
    entries: VecDeque<Cut>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, text: &str, literal: bool, merge: bool, backward: bool) {
        const ENTRIES: usize = 50;
        // Never offer a fragment of an oversized cut as if it were the whole thing.
        if text.len() > PASTE_LIMIT
            || merge
                && self
                    .entries
                    .back()
                    .is_none_or(|last| last.text.len() + text.len() > PASTE_LIMIT)
        {
            *self = Self::default();
            return;
        }
        while self.bytes + text.len() > PASTE_LIMIT || (!merge && self.entries.len() == ENTRIES) {
            if let Some(old) = self.entries.pop_front() {
                self.bytes -= old.text.len();
            }
        }
        self.bytes += text.len();
        if merge && let Some(last) = self.entries.back_mut() {
            if backward {
                last.text.insert_str(0, text);
            } else {
                last.text.push_str(text);
            }
            last.literal |= literal;
        } else {
            self.entries.push_back(Cut {
                text: text.into(),
                literal,
            });
        }
    }
}

impl Composer {
    pub(super) fn kill(&mut self, to: usize, previous: Edit) {
        let range = to.min(self.caret)..to.max(self.caret);
        if range.is_empty() {
            return;
        }
        self.kills.push(
            &self.text[range.clone()],
            self.literal(),
            matches!(previous, Edit::Kill),
            to < self.caret,
        );
        self.replace(range, "");
        self.last = Edit::Kill;
    }

    pub(super) fn yank(&mut self, range: Range<usize>) {
        let Some(entry) = self.kills.entries.pop_back() else {
            return;
        };
        // The caret can snap beyond the inserted bytes when adjacent graphemes join.
        let inserted = range.start..range.start + entry.text.len();
        self.replace(range, &entry.text);
        if entry.literal {
            self.protect_prompt();
        }
        self.kills.entries.push_back(entry);
        self.last = Edit::Yank(inserted);
    }

    pub(super) fn cycle_yank(&mut self, previous: Edit) {
        if let Edit::Yank(range) = previous
            && self.kills.entries.len() > 1
        {
            self.kills.entries.rotate_right(1);
            self.yank(range);
        }
    }
}
