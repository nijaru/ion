use ion_core::Seq;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key, ToolDisplay,
    display::{clip_left, width},
    view::Hit,
};

use super::TuiApp;

#[derive(Default)]
pub(super) struct Search {
    query: String,
    confirmed: bool,
    hits: Vec<Hit>,
    selected: usize,
    scanned: Option<(Seq, u16, bool)>,
}

impl Search {
    pub fn hit(&self) -> Option<Hit> {
        self.hits.get(self.selected).copied()
    }

    pub fn header(&self, w: u16) -> String {
        let at = self.hit().map_or(0, |_| self.selected + 1);
        let n = self.hits.len();
        let (caret, full, short) = if self.confirmed {
            ("", " · n/N next/prev · Esc clear", " · Esc")
        } else {
            ("_", " · Enter jump · Esc clear", " · Enter · Esc")
        };
        let count = format!(" · {at}/{n}");
        let query = &self.query;
        let cols = width(query, w);
        let full = format!("{caret}{count}{full}");
        let short = format!("{caret}{count}{short}");
        let escape = format!("{caret}{count} · Esc");
        for keys in [&full, &short, &escape] {
            if "Search: ".len() + cols + width(keys, w) <= usize::from(w) {
                return format!("Search: {query}{keys}");
            }
        }
        let count = format!(" {at}/{n}");
        let escape = format!("{count} Esc");
        let min_query = if cols <= 3 {
            cols
        } else {
            1 + query
                .graphemes(true)
                .next_back()
                .map_or(0, |g| width(g, w))
                .max(2)
        };
        for keys in [escape.as_str(), &count] {
            let used = 1 + width(keys, w);
            if used + min_query <= usize::from(w) {
                return format!("/{}{keys}", clip_left(query, w - used as u16));
            }
        }
        if w == 0 {
            return String::new();
        }
        format!("/{}", clip_left(query, w - 1))
    }

    fn insert(&mut self, text: &str) {
        const LIMIT: usize = 1024;
        for c in text.chars().take_while(|&c| !c.is_control()) {
            if self.query.len() + c.len_utf8() > LIMIT {
                break;
            }
            self.query.push(c);
        }
        self.scanned = None;
    }
}

impl TuiApp {
    pub(super) fn invalidate_search(&mut self) {
        if let Some(search) = &mut self.search {
            search.scanned = None;
        }
    }

    pub(super) fn paste_search(&mut self, text: &str) -> bool {
        if let Some(search) = self.search.as_mut().filter(|s| !s.confirmed) {
            search.insert(text);
            return true;
        }
        false
    }

    pub(super) fn update_search(&mut self) {
        let Some(search) = &mut self.search else {
            return;
        };
        let stamp = (self.transcript.rev(), self.size.0, self.thinking);
        if search.scanned == Some(stamp) {
            return;
        }
        let old = search.hit();
        self.viewport
            .set_geometry(self.size.0, true, self.thinking, ToolDisplay::default());
        search.hits = self.viewport.find(
            self.transcript.items(),
            self.live_rows.slices(),
            &search.query,
        );
        search.selected = old
            .and_then(|hit| search.hits.iter().position(|&h| h == hit))
            .unwrap_or_else(|| search.selected.min(search.hits.len().saturating_sub(1)));
        search.scanned = Some(stamp);
        if search.confirmed && self.viewport.is_at_hit() {
            if let Some(hit) = search.hit() {
                self.viewport.jump(hit);
            } else {
                self.viewport.leave_hit();
            }
        }
    }

    pub(super) fn search_key(&mut self, key: Key) -> bool {
        if let Some(search) = &mut self.search {
            match key {
                Key::Escape => {
                    self.search = None;
                    self.viewport.leave_hit();
                }
                Key::Enter if !search.confirmed => {
                    search.confirmed = true;
                    self.update_search();
                    if let Some(hit) = self.search.as_ref().and_then(Search::hit) {
                        self.viewport.jump(hit);
                    }
                }
                Key::Backspace if !search.confirmed => {
                    if let Some((i, _)) = search.query.grapheme_indices(true).next_back() {
                        search.query.truncate(i);
                        search.scanned = None;
                    }
                }
                Key::Char(c) if !search.confirmed => search.insert(c.encode_utf8(&mut [0; 4])),
                Key::Char('n' | 'N') => {
                    self.update_search();
                    if let Some(search) = &mut self.search
                        && !search.hits.is_empty()
                    {
                        let n = search.hits.len();
                        let by = if key == Key::Char('n') { 1 } else { n - 1 };
                        search.selected = (search.selected + by) % n;
                        self.viewport.jump(search.hits[search.selected]);
                    }
                }
                Key::Char('/') => self.search = Some(Search::default()),
                _ => return false,
            }
        } else if key == Key::Char('/') {
            self.search = Some(Search::default());
        } else {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests;
