use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ion_core::{
    Item, ItemId, Seq,
    sqlite::{PAGE_BUDGET, SearchQuery, SqliteHistory},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key, ToolDisplay, Viewport,
    display::{clip_left, width},
    view::{Hit, live_hits, normalize},
};

use super::TuiApp;

pub(crate) mod log;

pub(super) const FIND_KEY: Key = Key::CtrlShift('f');

fn direction(key: Key) -> Option<isize> {
    match key {
        Key::Enter | Key::Ctrl('g') => Some(1),
        Key::ShiftEnter | Key::CtrlShift('g') => Some(-1),
        _ => None,
    }
}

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
    jump: bool,
    from_fullscreen: bool,
    committed: Vec<Hit>,
    /// Item-level hits from the paged full-content scan, in journal order.
    full: Option<Full>,
    live: Vec<Hit>,
    selected: usize,
    scanned: Option<Committed>,
    live_dirty: bool,
    live_lead: bool,
}

/// Paged substring scan over the detached journal snapshot, continuing one
/// budgeted page per frame until the journal is exhausted or cancelled.
struct Full {
    cursor: Option<Seq>,
    hits: Vec<Hit>,
    done: bool,
    cancel: Arc<AtomicBool>,
}

impl Search {
    pub fn hit(&self) -> Option<Hit> {
        let full = self.full.as_ref().map_or(0, |f| f.hits.len());
        if self.selected < self.committed.len() {
            self.committed.get(self.selected).copied()
        } else if self.selected < self.committed.len() + full {
            self.full
                .as_ref()?
                .hits
                .get(self.selected - self.committed.len())
                .copied()
        } else {
            self.live
                .get(self.selected - self.committed.len() - full)
                .copied()
        }
    }

    fn len(&self) -> usize {
        self.committed.len() + self.full.as_ref().map_or(0, |f| f.hits.len()) + self.live.len()
    }

    fn full_hits(&self) -> &[Hit] {
        self.full.as_ref().map_or(&[], |f| &f.hits)
    }

    pub fn header(&self, w: u16) -> String {
        let at = self.hit().map_or(0, |_| self.selected + 1);
        let n = self.len();
        let caret = "_";
        let full = " · Enter/Shift+Enter · Esc close";
        let short = " · Esc";
        // A "+" marks matches still arriving from the paged full-content scan.
        let more = self.full.as_ref().is_some_and(|f| !f.done);
        let count = format!(" · {at}/{n}{}", if more { "+" } else { "" });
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
                return format!("?{}{keys}", clip_left(query, w - used as u16));
            }
        }
        if w == 0 {
            return String::new();
        }
        format!("?{}", clip_left(query, w - 1))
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
        self.full = None;
        self.jump = true;
        self.live_changed();
    }

    pub(super) fn live_changed(&mut self) {
        self.live_dirty = true;
    }
}

/// Advances the paged full-content scan by one budgeted page over the
/// detached journal snapshot. Returns true while more matches may still
/// arrive. Preview hits win: an item with committed hits is not duplicated.
fn advance_full(
    search: &mut Search,
    viewport: &mut Viewport,
    items: &[Item],
    rev: Seq,
    history: Option<&SqliteHistory>,
) -> bool {
    let Some(history) = history else {
        return false;
    };
    let query = normalize(&search.query);
    if query.is_empty() {
        search.full = None;
        return false;
    }
    if search.full.as_ref().is_some_and(|f| f.done) {
        return false;
    }
    let after = search
        .full
        .as_ref()
        .map_or(Seq(0), |f| f.cursor.unwrap_or(Seq(0)));
    let cancel = search
        .full
        .as_ref()
        .map_or_else(|| Arc::new(AtomicBool::new(false)), |f| f.cancel.clone());
    let page = history.search(&SearchQuery {
        text: &query,
        after,
        budget: PAGE_BUDGET,
        cancel: &cancel,
    });
    let Ok(page) = page else {
        if let Some(f) = search.full.as_mut() {
            f.done = true;
        }
        return false;
    };
    // Collect first: the mutable `full` borrow cannot alias the dedup reads.
    let mut found: Vec<Hit> = Vec::new();
    let mut pending: Option<Seq> = None;
    for seq in page.hits {
        let i = items
            .partition_point(|item| item.id.seq <= seq)
            .saturating_sub(1);
        // A hit attaches only to the item whose seq matches exactly. The
        // snapshot can run ahead of the transcript while streaming: a record
        // that has not been applied yet holds the cursor so its match is
        // re-examined once it lands, instead of borrowing a previous item's
        // anchor. A record that will never produce an item is skipped.
        let Some(id) = items.get(i).map(|item| item.id).filter(|id| id.seq == seq) else {
            pending = pending.or((seq > rev).then_some(seq));
            continue;
        };
        let dup = search.committed.iter().any(|hit| hit.item() == Some(id))
            || search.full_hits().iter().any(|hit| hit.item() == Some(id))
            || found.iter().any(|hit| hit.item() == Some(id));
        if dup {
            continue;
        }
        if let Some(hit) = viewport.item_hit(items, i, &query) {
            found.push(hit);
        }
    }
    let full = search.full.get_or_insert_with(|| Full {
        cursor: None,
        hits: Vec::new(),
        done: false,
        cancel,
    });
    full.hits.extend(found);
    full.cursor = match pending {
        // `after` is exclusive, so resume at the record just before the
        // first unresolved hit.
        Some(seq) => Some(Seq(seq.0.saturating_sub(1))),
        None => page.next,
    };
    full.done = page.complete && pending.is_none();
    !full.done
}

impl TuiApp {
    pub(super) fn invalidate_search(&mut self) {
        if let Some(search) = &mut self.search {
            search.scanned = None;
        }
    }

    pub(super) fn paste_search(&mut self, text: &str) -> bool {
        if let Some(search) = self.search.as_mut() {
            search.insert(text);
            return true;
        }
        false
    }

    pub(super) fn update_search(&mut self) {
        let h = usize::from(self.size.1.saturating_sub(self.viewer_header_rows()));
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
        if scan {
            self.viewport
                .set_geometry(stamp.width, true, stamp.thinking, ToolDisplay::default());
            let query = normalize(&search.query);
            search.committed = self.viewport.committed_hits(items, &query);
            search.scanned = Some(stamp);
        }
        let more = advance_full(
            search,
            &mut self.viewport,
            items,
            self.transcript.rev(),
            self.history.as_deref(),
        );
        if !scan && !scan_live && !more {
            return;
        }
        let jump = std::mem::take(&mut search.jump);
        let old = search.hit();
        let query = normalize(&search.query);
        if scan_live {
            search.live = live_hits(live, &query);
            search.live_dirty = false;
            search.live_lead = lead;
        }
        if jump {
            search.selected = self.viewport.nearest_hit(
                items,
                live.iter().map(|rows| rows.len()).sum(),
                h,
                &search.committed,
                &search.live,
            );
        } else if search.hit() != old {
            search.selected = old
                .and_then(|hit| {
                    if scan && let Some(i) = search.committed.iter().position(|&h| h == hit) {
                        return Some(i);
                    }
                    if let Some(i) = search.full_hits().iter().position(|&h| h == hit) {
                        return Some(search.committed.len() + i);
                    }
                    search
                        .live
                        .iter()
                        .position(|&h| h == hit)
                        .map(|i| search.committed.len() + search.full_hits().len() + i)
                })
                .unwrap_or_else(|| search.selected.min(search.len().saturating_sub(1)));
        }
        if jump || self.viewport.is_at_hit() {
            if let Some(hit) = search.hit() {
                self.viewport.jump(hit);
            } else {
                self.viewport.leave_hit();
            }
        }
    }

    pub(super) fn search_from_fullscreen(&mut self) {
        self.set_mode(super::Mode::Viewer);
        self.search = Some(Search {
            from_fullscreen: true,
            ..Search::default()
        });
    }

    fn close_search(&mut self) {
        if let Some(search) = self.search.take() {
            self.viewport.leave_hit();
            if search.from_fullscreen {
                self.set_mode(super::Mode::Fullscreen);
            }
        }
    }

    pub(super) fn search_key(&mut self, key: Key) -> bool {
        if key == FIND_KEY {
            if self.search.is_some() {
                self.close_search();
            } else {
                self.search = Some(Search::default());
            }
            return true;
        }
        let Some(search) = &mut self.search else {
            return false;
        };
        match key {
            Key::Escape => self.close_search(),
            Key::Backspace => {
                if let Some((i, _)) = search.query.grapheme_indices(true).next_back() {
                    search.query.truncate(i);
                    search.query_changed();
                }
            }
            Key::Ctrl('u') => {
                search.query.clear();
                search.query_changed();
            }
            Key::Char(c) => search.insert(c.encode_utf8(&mut [0; 4])),
            key if let Some(by) = direction(key) => {
                self.update_search();
                if let Some(search) = &mut self.search
                    && search.len() != 0
                {
                    let n = search.len();
                    search.selected = (search.selected + if by < 0 { n - 1 } else { 1 }) % n;
                    if let Some(hit) = search.hit() {
                        self.viewport.jump(hit);
                    }
                }
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests;
