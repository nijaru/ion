use ion_core::ItemId;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key, ToolDisplay,
    display::{clip_left, width},
    view::{Hit, live_hits, normalize},
};

use super::TuiApp;

pub(crate) mod log;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Committed {
    len: usize,
    last: Option<ItemId>,
    width: u16,
    thinking: bool,
    artifacts: u64,
}

#[derive(Default)]
pub(super) struct Search {
    query: String,
    confirmed: bool,
    committed: Vec<Hit>,
    live: Vec<Hit>,
    selected: usize,
    scanned: Option<Committed>,
    live_dirty: bool,
    live_lead: bool,
}

impl Search {
    pub fn hit(&self) -> Option<Hit> {
        if self.selected < self.committed.len() {
            self.committed.get(self.selected).copied()
        } else {
            self.live.get(self.selected - self.committed.len()).copied()
        }
    }

    fn len(&self) -> usize {
        self.committed.len() + self.live.len()
    }

    pub fn header(&self, w: u16) -> String {
        let at = self.hit().map_or(0, |_| self.selected + 1);
        let n = self.len();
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
        self.query_changed();
    }

    fn query_changed(&mut self) {
        self.scanned = None;
        self.live_changed();
    }

    pub(super) fn live_changed(&mut self) {
        self.live_dirty = true;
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
        let items = self.transcript.items();
        let stamp = Committed {
            len: items.len(),
            last: items.last().map(|item| item.id),
            width: self.size.0,
            thinking: self.thinking,
            artifacts: self.viewport.artifact_version(),
        };
        let scan = search.scanned != Some(stamp);
        let live = self.live_rows.slices();
        let lead = !live[0].is_empty();
        let scan_live = search.live_dirty
            || lead != search.live_lead
            || (!search.live.is_empty() && !self.live_rows.has_content());
        if !scan && !scan_live {
            return;
        }
        let old = search.hit();
        let query = normalize(&search.query);
        if scan {
            self.viewport
                .set_geometry(stamp.width, true, stamp.thinking, ToolDisplay::default());
            search.committed = self.viewport.committed_hits(items, &query);
            search.scanned = Some(stamp);
        }
        if scan_live {
            search.live = live_hits(live, &query);
            search.live_dirty = false;
            search.live_lead = lead;
        }
        if search.hit() != old {
            search.selected = old
                .and_then(|hit| {
                    if scan && let Some(i) = search.committed.iter().position(|&h| h == hit) {
                        return Some(i);
                    }
                    search
                        .live
                        .iter()
                        .position(|&h| h == hit)
                        .map(|i| search.committed.len() + i)
                })
                .unwrap_or_else(|| search.selected.min(search.len().saturating_sub(1)));
        }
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
                        search.query_changed();
                    }
                }
                Key::Char(c) if !search.confirmed => search.insert(c.encode_utf8(&mut [0; 4])),
                Key::Char('n' | 'N') => {
                    self.update_search();
                    if let Some(search) = &mut self.search
                        && search.len() != 0
                    {
                        let n = search.len();
                        let by = if key == Key::Char('n') { 1 } else { n - 1 };
                        search.selected = (search.selected + by) % n;
                        if let Some(hit) = search.hit() {
                            self.viewport.jump(hit);
                        }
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
