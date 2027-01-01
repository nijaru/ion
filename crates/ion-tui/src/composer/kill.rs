use super::{Composer, Edit, Fold, Literal, Range, VecDeque, paste};

pub(super) const KILL_BYTES: usize = 1024 * 1024;

struct Cut {
    text: String,
    folds: Vec<Fold>,
    literal: bool,
}

impl Cut {
    fn bytes(&self) -> usize {
        self.text.len() + paste::bytes(&self.folds)
    }

    fn append(&mut self, mut other: Cut) {
        for fold in &mut other.folds {
            fold.raw.start += self.text.len();
            fold.raw.end += self.text.len();
        }
        self.folds.extend(other.folds);
        self.text.push_str(&other.text);
        self.literal |= other.literal;
    }
}

#[derive(Default)]
pub(super) struct Ring {
    entries: VecDeque<Cut>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, mut cut: Cut, merge: bool, backward: bool) {
        const ENTRIES: usize = 50;
        if merge {
            // An oversized cut invalidates the entire consecutive kill sequence.
            let Some(mut last) = self.entries.pop_back() else {
                return;
            };
            self.bytes -= last.bytes();
            if !backward {
                std::mem::swap(&mut last, &mut cut);
            }
            cut.append(last);
        }
        let size = cut.bytes();
        if size > KILL_BYTES {
            *self = Self::default();
            return;
        }
        while self.bytes + size > KILL_BYTES || self.entries.len() == ENTRIES {
            if let Some(old) = self.entries.pop_front() {
                self.bytes -= old.bytes();
            }
        }
        self.bytes += size;
        self.entries.push_back(cut);
    }
}

impl Composer {
    /// Cut text survives submission, but belongs only to this editor.
    pub fn has_cuts(&self) -> bool {
        !self.kills.entries.is_empty()
    }

    pub(super) fn kill(&mut self, to: usize, previous: Edit) {
        let range = to.min(self.caret)..to.max(self.caret);
        if range.is_empty() {
            return;
        }
        let folds = self
            .folds
            .iter()
            .filter(|f| range.start <= f.raw.start && f.raw.end <= range.end)
            .cloned()
            .map(|mut f| {
                f.raw = f.raw.start - range.start..f.raw.end - range.start;
                f
            })
            .collect();
        let cut = Cut {
            text: self.text[range.clone()].to_owned(),
            folds,
            literal: self.literal(),
        };
        self.kills
            .push(cut, matches!(previous, Edit::Kill), to < self.caret);
        self.replace(range, "");
        self.last = Edit::Kill;
    }

    pub(super) fn yank(&mut self, range: Range<usize>, original: Literal) {
        let Some(entry) = self.kills.entries.pop_back() else {
            return;
        };
        // The caret can snap beyond the inserted bytes when adjacent graphemes join.
        let inserted = range.start..range.start + entry.text.len();
        let command = self.command_at(range.start);
        // Alt+Y replaces the previous yank as one undoable edit. Inherit
        // intent from the draft before Ctrl+Y, not the cut being removed.
        self.edit(range, &entry.text, false, original);
        if !command && !entry.folds.is_empty() {
            self.insert_folds(
                inserted.start,
                entry.folds.iter().cloned().map(|mut f| {
                    f.raw.start += inserted.start;
                    f.raw.end += inserted.start;
                    f
                }),
            );
            self.caret = self.snap(inserted.end, true);
        }
        // Literal protection belongs to the restored prefix, not to an
        // argument yanked into a command the user already typed.
        if entry.literal && inserted.contains(&(self.text.len() - self.text.trim_start().len())) {
            self.protect_prompt();
        }
        self.kills.entries.push_back(entry);
        self.last = Edit::Yank {
            range: inserted,
            original,
        };
    }

    pub(super) fn cycle_yank(&mut self, previous: Edit) {
        if let Edit::Yank { range, original } = previous
            && self.kills.entries.len() > 1
        {
            self.kills.entries.rotate_right(1);
            self.yank(range, original);
        }
    }
}
