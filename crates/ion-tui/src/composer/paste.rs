use super::{Composer, Range};

// Positions in the draft always refer to real bytes. Only layout sees labels;
// typing the same label cannot create a paste or change submitted text.
#[derive(Clone)]
pub(super) struct Fold {
    pub raw: Range<usize>,
    label: String,
}

pub(super) fn bytes(folds: &[Fold]) -> usize {
    std::mem::size_of_val(folds) + folds.iter().map(|f| f.label.len()).sum::<usize>()
}

#[derive(Default)]
pub(super) struct Projection {
    text: String,
    spans: Vec<(Range<usize>, Range<usize>)>,
}

impl Projection {
    pub fn rebuild(&mut self, text: &str, folds: &[Fold]) {
        self.text.clear();
        self.spans.clear();
        let mut start = 0;
        for fold in folds {
            self.text.push_str(&text[start..fold.raw.start]);
            let at = self.text.len();
            self.text.push_str(&fold.label);
            self.spans.push((fold.raw.clone(), at..self.text.len()));
            start = fold.raw.end;
        }
        if !folds.is_empty() {
            self.text.push_str(&text[start..]);
        }
    }

    pub fn visible<'a>(&'a self, text: &'a str) -> &'a str {
        if self.spans.is_empty() {
            text
        } else {
            &self.text
        }
    }

    pub fn display(&self, at: usize) -> usize {
        let i = self.spans.partition_point(|(raw, _)| raw.start < at);
        if i == 0 {
            return at;
        }
        let (raw, shown) = &self.spans[i - 1];
        shown.end + at.saturating_sub(raw.end)
    }

    pub fn original(&self, at: usize, right: bool) -> usize {
        let i = self.spans.partition_point(|(_, shown)| shown.start < at);
        if i == 0 {
            return at;
        }
        let (raw, shown) = &self.spans[i - 1];
        if at < shown.end {
            if right { raw.end } else { raw.start }
        } else {
            raw.end + (at - shown.end)
        }
    }
}

impl Composer {
    pub fn paste(&mut self, text: &str) {
        let normalized;
        let text = if text.contains('\r') {
            normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            normalized.as_str()
        } else {
            text
        };
        let start = self.caret;
        // Explicit shell and slash command arguments must remain inspectable.
        let command = self.command_at(start);
        self.insert(text);
        let lines = text.lines().count();
        if command || (lines <= 10 && text.chars().nth(1000).is_none()) {
            return;
        }
        let raw = start..start + text.len();
        let label = if lines > 1 {
            format!("[Paste · {lines} lines]")
        } else {
            format!("[Paste · {} chars]", text.chars().count())
        };
        self.insert_folds(start, [Fold { raw, label }]);
    }

    pub(super) fn command_at(&self, at: usize) -> bool {
        super::command_prefix(&self.text[..at]).is_some() && !self.literal()
    }

    pub(super) fn insert_folds(&mut self, start: usize, folds: impl IntoIterator<Item = Fold>) {
        let i = self.folds.partition_point(|f| f.raw.start < start);
        self.folds.splice(i..i, folds);
        self.projection.rebuild(&self.text, &self.folds);
    }

    /// Raw byte range around the caret, excluding the neighboring pastes.
    /// A caret at a fold edge belongs to the editable side of that edge.
    pub fn unfolded_range(&self) -> Range<usize> {
        let i = self
            .folds
            .partition_point(|fold| fold.raw.end <= self.caret);
        let start = i.checked_sub(1).map_or(0, |j| self.folds[j].raw.end);
        let end = self
            .folds
            .get(i)
            .map_or(self.text.len(), |fold| fold.raw.start);
        start..end
    }

    /// Only visible text may participate in completion or line continuation.
    pub fn is_folded(&self, range: Range<usize>) -> bool {
        self.folds
            .iter()
            .any(|f| f.raw.start < range.end && range.start < f.raw.end)
    }

    pub(super) fn shift_folds(&mut self, range: Range<usize>, inserted: usize) {
        self.folds.retain_mut(|fold| {
            if fold.raw.start >= range.end {
                fold.raw =
                    fold.raw.start - range.len() + inserted..fold.raw.end - range.len() + inserted;
                true
            } else {
                fold.raw.end <= range.start
            }
        });
    }

    pub(super) fn snap(&self, at: usize, right: bool) -> usize {
        for fold in &self.folds {
            if fold.raw.start >= at {
                break;
            }
            if at < fold.raw.end {
                return if right { fold.raw.end } else { fold.raw.start };
            }
        }
        at
    }
}
