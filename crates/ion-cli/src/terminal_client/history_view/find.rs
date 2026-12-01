//! The query is local to a committed history viewport. No composer input or
//! persistent search index is borrowed by this editor.
use unicode_segmentation::UnicodeSegmentation;

use super::block_presenter::Anchor;
use crate::keybindings::KeyAction;

const QUERY_BYTES: usize = 512;
pub(super) const MAX_HITS: usize = 256;

#[derive(Default)]
enum Matches {
    #[default]
    Unsubmitted,
    Scan {
        backwards: bool,
    },
    Ready {
        hits: Vec<Anchor>,
        selected: usize,
        limited: bool,
    },
}

#[derive(Default)]
pub(super) struct Find {
    query: String,
    caret: usize,
    matches: Matches,
}

impl Find {
    pub(super) fn query(&self) -> (&str, usize) {
        (&self.query, self.caret)
    }

    pub(super) fn insert(&mut self, text: &str) {
        let mut budget = QUERY_BYTES - self.query.len();
        let mut accepted = String::new();
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            if ch.len_utf8() > budget {
                break;
            }
            budget -= ch.len_utf8();
            accepted.push(ch);
        }
        if !accepted.is_empty() {
            self.query.insert_str(self.caret, &accepted);
            self.caret += accepted.len();
            self.matches = Matches::Unsubmitted;
        }
    }

    pub(super) fn edit(&mut self, action: KeyAction) -> bool {
        let previous = || {
            self.query[..self.caret]
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(byte, _)| byte)
        };
        let next = || {
            self.caret
                + self.query[self.caret..]
                    .graphemes(true)
                    .next()
                    .map_or(0, str::len)
        };
        match action {
            KeyAction::Left => self.caret = previous(),
            KeyAction::Right => self.caret = next(),
            KeyAction::LineStart => self.caret = 0,
            KeyAction::LineEnd => self.caret = self.query.len(),
            KeyAction::Backspace if self.caret > 0 => {
                let start = previous();
                self.query.drain(start..self.caret);
                self.caret = start;
                self.matches = Matches::Unsubmitted;
                return true;
            }
            KeyAction::Delete if self.caret < self.query.len() => {
                let end = next();
                self.query.drain(self.caret..end);
                self.matches = Matches::Unsubmitted;
                return true;
            }
            _ => {}
        }
        false
    }

    pub(super) fn step(&mut self, backwards: bool) -> Option<Anchor> {
        match &mut self.matches {
            Matches::Unsubmitted if !self.query.trim().is_empty() => {
                self.matches = Matches::Scan { backwards };
            }
            Matches::Ready { hits, selected, .. } if !hits.is_empty() => {
                *selected = if backwards {
                    (*selected + hits.len() - 1) % hits.len()
                } else {
                    (*selected + 1) % hits.len()
                };
                return Some(hits[*selected]);
            }
            _ => {}
        }
        None
    }

    pub(super) fn page_changed(&mut self, backwards: bool) {
        if !matches!(self.matches, Matches::Unsubmitted) {
            self.matches = Matches::Scan { backwards };
        }
    }

    pub(super) fn request(&self) -> Option<&str> {
        matches!(self.matches, Matches::Scan { .. }).then(|| self.query.trim())
    }

    pub(super) fn complete(&mut self, mut hits: Vec<Anchor>) -> Option<Anchor> {
        let Matches::Scan { backwards } = self.matches else {
            unreachable!("find result is for the current submitted query");
        };
        let limited = hits.len() > MAX_HITS;
        hits.truncate(MAX_HITS);
        let selected = if backwards {
            hits.len().saturating_sub(1)
        } else {
            0
        };
        let hit = hits.get(selected).copied();
        self.matches = Matches::Ready {
            hits,
            selected,
            limited,
        };
        hit
    }

    pub(super) fn status(&self) -> String {
        match &self.matches {
            Matches::Unsubmitted => "Enter to find".into(),
            Matches::Scan { .. } => "Waiting for page".into(),
            Matches::Ready { hits, .. } if hits.is_empty() => "No matches".into(),
            Matches::Ready {
                hits,
                selected,
                limited,
            } => format!(
                "{}/{}{} matches",
                selected + 1,
                hits.len(),
                if *limited { "+" } else { "" },
            ),
        }
    }
}
