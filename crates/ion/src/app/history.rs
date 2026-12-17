use ion_session::{Item, Seq};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Key, ToolDisplay, Viewport,
    display::{clip_left, width},
    view::{Hit, live_hits, normalize},
};

use super::TuiApp;

pub(crate) mod log;
mod reader;
pub(super) mod selection;
pub(super) use reader::Reader;

pub(super) const FIND_KEY: Key = Key::CtrlShift('f');

// Follow mode sits past the newest result. Never wrap into an unrelated
// result when an inspection key is repeated at either end.
fn adjacent(
    items: &[Item],
    at: Option<ion_session::ItemId>,
    older: bool,
    matches: impl Fn(&Item) -> bool,
) -> Option<&Item> {
    if older {
        let end = at.map_or(items.len(), |id| items.partition_point(|i| i.id < id));
        items[..end].iter().rev().find(|i| matches(i))
    } else {
        let id = at?;
        items[items.partition_point(|i| i.id <= id)..]
            .iter()
            .find(|i| matches(i))
    }
}

fn direction(key: Key) -> Option<isize> {
    match key {
        Key::Enter | Key::Ctrl('g') => Some(1),
        Key::ShiftEnter | Key::CtrlShift('g') => Some(-1),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Committed {
    width: u16,
    thinking: bool,
    artifacts: u64,
}

#[derive(Default)]
pub(super) struct Search {
    // History has one transient header slot; feedback yields to the next input.
    feedback: Option<&'static str>,
    query: String,
    jump: bool,
    steps: isize,
    preview_pending: bool,
    next: usize,
    from_fullscreen: bool,
    committed: Vec<Hit>,
    /// Item-level hits from the paged full-content scan, in journal order.
    full: Option<Full>,
    live: Vec<Hit>,
    selected: usize,
    // Selected source and its match number within that item before reflow.
    restore: Option<(Hit, usize)>,
    scanned: Option<Committed>,
    live_dirty: bool,
}

struct Full {
    cursor: Seq,
    hits: Vec<Hit>,
    done: bool,
    pending: Option<reader::Pending>,
}

impl Search {
    pub(super) fn ready(&mut self) -> bool {
        self.full
            .as_mut()
            .and_then(|f| f.pending.as_mut())
            .is_some_and(reader::Pending::ready)
    }

    pub fn hit(&self) -> Option<Hit> {
        self.committed
            .iter()
            .chain(self.full_hits())
            .chain(&self.live)
            .nth(self.selected)
            .copied()
    }

    // Each section is ordered by item. Full-content matches exclude items
    // already found in the preview, and the live tail has no item ID.
    fn item_hits(&self, hit: Hit) -> (usize, &[Hit]) {
        let mut base = 0;
        for section in [
            self.committed.as_slice(),
            self.full_hits(),
            self.live.as_slice(),
        ] {
            let start = section.partition_point(|h| h.item() < hit.item());
            let rest = &section[start..];
            let count = rest.partition_point(|h| h.item() == hit.item());
            if count != 0 {
                return (base + start, &rest[..count]);
            }
            base += section.len();
        }
        (base, &[])
    }

    fn len(&self) -> usize {
        self.committed.len() + self.full.as_ref().map_or(0, |f| f.hits.len()) + self.live.len()
    }

    fn full_hits(&self) -> &[Hit] {
        self.full.as_ref().map_or(&[], |f| &f.hits)
    }

    pub fn header(&self, w: u16) -> String {
        if let Some(msg) = self.feedback {
            return crate::display::clip(msg, w);
        }
        let at = self.hit().map_or(0, |_| self.selected + 1);
        let n = self.len();
        let caret = "_";
        let full = " · Enter/Shift+Enter · Esc close";
        let short = " · Esc";
        // A "+" marks matches still arriving from the paged full-content scan.
        let more = self.preview_pending || self.full.as_ref().is_some_and(|f| !f.done);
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
        self.restore = None;
        self.steps = 0;
        self.jump = true;
        self.live_changed();
    }

    pub(super) fn live_changed(&mut self) {
        self.live_dirty = true;
    }
}

impl Full {
    fn advance(
        &mut self,
        reader: &Reader,
        query: &str,
        rev: Seq,
        items: &[Item],
        viewport: &mut Viewport,
        previews: &[Hit],
    ) {
        if let Some(mut pending) = self.pending.take_if(reader::Pending::ready) {
            // The detached reader may already see later commits. Only advance
            // through the applied revision captured when requesting this page.
            self.cursor = pending.through;
            if let Some(page) = pending.result.take().flatten() {
                if let Some(next) = page.next {
                    self.cursor = next.min(self.cursor);
                }
                for seq in page.hits.into_iter().take_while(|seq| *seq <= self.cursor) {
                    let Ok(i) = items
                        .binary_search_by_key(&ion_session::ItemId { seq, sub: 0 }, |item| item.id)
                    else {
                        continue;
                    };
                    if previews
                        .binary_search_by_key(&Some(items[i].id), |hit| hit.item())
                        .is_err()
                        && let Some(hit) = viewport.item_hit(&items[i])
                    {
                        self.hits.push(hit);
                    }
                }
            }
        }
        self.done = self.cursor >= rev;
        if !self.done && self.pending.is_none() {
            self.pending = reader.request(query, self.cursor, rev);
        }
    }
}

impl TuiApp {
    pub(super) fn dismiss_feedback(&mut self) {
        if self.search.as_ref().is_some_and(|s| s.feedback.is_some()) {
            self.search = None;
            self.scheduler.immediate();
        }
    }

    pub(super) fn step_change(&mut self, older: bool) {
        let at = match self.viewport.anchor() {
            Some(crate::Anchor::Item { id, .. }) => Some(id),
            _ => None,
        };
        if let Some(item) = adjacent(self.transcript.items(), at, older, |item| {
            self.transcript.change_paths(item.id.seq).is_some()
        }) {
            self.viewport.focus_item(item.id);
        } else {
            self.feedback(if older {
                "No earlier change"
            } else {
                "No later change"
            });
        }
    }

    pub(super) fn revise_visible(&mut self) {
        self.set_view_geometry();
        let h = self.history_height();
        let Some(item) = self
            .viewport
            .first_visible(self.transcript.items(), &self.live_rows, h)
            .filter(|item| self.transcript.change_paths(item.id.seq).is_some())
        else {
            return self.feedback("Scroll to an edit or write to revise it");
        };
        let id = item.id;
        self.set_mode(self.previous);
        self.open_change(id, true);
    }

    pub(super) fn copy_item(&mut self) {
        use crate::screen::CLIPBOARD_LIMIT;
        use ion_session::ItemKind;

        if self.transcript.rev() < self.replay_through {
            return self.feedback("Session history is loading · Try again");
        }
        self.set_view_geometry();
        let h = self.history_height();
        let item = self
            .viewport
            .first_visible(self.transcript.items(), &self.live_rows, h);
        let mut text = String::new();
        match item.map(|i| &i.kind) {
            Some(ItemKind::User(msg) | ItemKind::Steer(msg) | ItemKind::Assistant(msg)) => {
                for part in msg.parts.iter().filter_map(ion_ai::ContentPart::text) {
                    if text.len() + part.len() > CLIPBOARD_LIMIT {
                        return self.feedback("Item exceeds 64 KiB clipboard limit");
                    }
                    text.push_str(part);
                }
            }
            Some(ItemKind::Operator(s) | ItemKind::Tool { preview: s, .. }) => {
                if s.len() > CLIPBOARD_LIMIT {
                    return self.feedback("Item exceeds 64 KiB clipboard limit");
                }
                text.push_str(s);
            }
            _ => {}
        }
        if text.trim().is_empty() {
            self.feedback("No text to copy at top of History");
        } else {
            self.copy = Some(text);
            self.feedback("Clipboard copy requested · History item");
        }
    }

    fn feedback(&mut self, msg: &'static str) {
        self.search = Some(Search {
            feedback: Some(msg),
            ..Search::default()
        });
    }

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
        if search.feedback.is_some() {
            return;
        }
        let items = self.transcript.items();
        let old = search.hit();
        let stamp = Committed {
            width: crate::display::content_width(self.size.0),
            thinking: self.thinking,
            artifacts: self.viewport.artifact_version(),
        };
        let reset = search.scanned != Some(stamp);
        if reset {
            if !search.jump && search.restore.is_none() {
                search.restore = old.map(|hit| (hit, search.selected - search.item_hits(hit).0));
            }
            search.next = 0;
            search.committed.clear();
            search.full = None;
            search.scanned = Some(stamp);
        }
        let next = &mut search.next;
        let scan = reset || *next < items.len();
        let live = self.live_rows.search_slices();
        let scan_live = search.live_dirty;
        if !scan
            && !scan_live
            && search
                .full
                .as_ref()
                .is_none_or(|f| f.done && f.cursor == self.transcript.rev())
        {
            return;
        }
        let query = normalize(&search.query);
        if scan {
            self.viewport
                .set_geometry(stamp.width, true, stamp.thinking, ToolDisplay::default());
            if query.is_empty() {
                *next = items.len();
            }
            // Yield between layouts even on fast machines. Appends resume
            // at the first unseen item; only projection changes restart.
            let start = Instant::now();
            let end = (*next + 16).min(items.len());
            while *next < end {
                self.viewport
                    .committed_hits(items, *next, &query, &mut search.committed);
                *next += 1;
                if start.elapsed() >= Duration::from_millis(3) {
                    break;
                }
            }
        }
        search.preview_pending = *next < items.len();
        if search.preview_pending {
            self.scheduler.immediate();
        } else if !query.is_empty()
            && let Some(reader) = &self.history
        {
            let full = search.full.get_or_insert_with(|| Full {
                cursor: Seq(0),
                hits: Vec::new(),
                done: false,
                pending: None,
            });
            full.advance(
                reader,
                &query,
                self.transcript.rev(),
                items,
                &mut self.viewport,
                &search.committed,
            );
            if !full.done && full.pending.is_none() {
                self.scheduler.immediate();
            }
        }
        let jump = search.jump && !search.preview_pending;
        if scan_live {
            search.live = live_hits(live, &query);
            search.live_dirty = false;
        }
        if (search.jump || search.restore.is_some()) && search.preview_pending {
            return;
        }
        if let Some((hit, ordinal)) = search.restore {
            // Prefer a stable source anchor. Live rows have none, and wrapping
            // within a line can change the source offset of a committed row.
            let (start, group) = search.item_hits(hit);
            let index = (!group.is_empty()).then(|| {
                let offset = group
                    .iter()
                    .position(|h| h.same_source(hit))
                    .unwrap_or_else(|| ordinal.min(group.len() - 1));
                start + offset
            });
            if index.is_none() && search.full.as_ref().is_some_and(|f| !f.done) {
                return;
            }
            search.restore = None;
            search.selected =
                index.unwrap_or_else(|| search.selected.min(search.len().saturating_sub(1)));
        } else if jump && (!search.committed.is_empty() || !search.live.is_empty()) {
            search.selected = self.viewport.nearest_hit(
                items,
                live.iter().map(|rows| rows.len()).sum(),
                h,
                &search.committed,
                &search.live,
            );
        } else if jump {
            search.selected = 0;
        } else if search.hit() != old {
            search.selected = old
                .and_then(|hit| {
                    let (start, group) = search.item_hits(hit);
                    group.iter().position(|&h| h == hit).map(|i| start + i)
                })
                .unwrap_or_else(|| search.selected.min(search.len().saturating_sub(1)));
        }
        if jump && (search.len() != 0 || search.full.as_ref().is_none_or(|f| f.done)) {
            search.jump = false;
            if search.len() != 0 {
                let n = search.len() as isize;
                search.selected = (search.selected as isize + search.steps).rem_euclid(n) as usize;
            }
        }
        if jump || self.viewport.is_at_hit() {
            if let Some(hit) = search.hit() {
                self.viewport.jump(hit);
            } else if self.viewport.is_at_hit() {
                if matches!(
                    self.viewport.anchor(),
                    Some(crate::view::Anchor::LiveTail { .. })
                ) {
                    self.viewport.follow();
                }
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
                if search.jump && search.scanned.is_none() {
                    self.update_search();
                }
                let Some(search) = &mut self.search else {
                    return true;
                };
                if search.jump {
                    search.steps += by;
                } else if search.len() != 0 {
                    search.restore = None;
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
